use crate::{ApiClientError, DiscoveryError, ExitClass};
use thiserror::Error;

/// A refusal from the import command, including its filesystem and API phases.
#[derive(Debug, Error)]
pub(crate) enum ImportError {
    #[error("hooks supports Claude only")]
    HooksSource,
    #[error("hooks requires --service")]
    HooksService,
    #[error("mcp requires --service")]
    McpService,
    #[error("import file reader could not finish")]
    FileReader(#[source] tokio::task::JoinError),
    #[error("hook reader could not finish")]
    HookReader(#[source] tokio::task::JoinError),
    #[error("the import reader could not finish")]
    McpReader(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Files(#[source] MigrationError),
    #[error("{0}")]
    McpSource(#[source] crate::executor::import_source::McpImportError),
    #[error("{0}")]
    Discovery(#[from] DiscoveryError),
    #[error("{0}")]
    Client(#[source] ApiClientError),
    #[error("hook source cannot be encoded")]
    HooksEncode(#[source] serde_json::Error),
    #[error("hooks exceed 64 KiB")]
    HooksBound,
    #[error("hook import refused: {0}")]
    HooksRequest(#[source] ApiClientError),
    #[error("{}", .0.to_string().escape_debug().to_string())]
    McpList(#[source] ApiClientError),
    #[error("the import configuration is invalid")]
    McpConfiguration(#[source] serde_json::Error),
    #[error("add {} failed: {source}; earlier servers may already have been added", name.escape_debug())]
    McpAdd {
        name: String,
        #[source]
        source: ApiClientError,
    },
}

impl ImportError {
    pub const fn exit_class(&self) -> ExitClass {
        match self {
            Self::HooksSource
            | Self::HooksService
            | Self::McpService
            | Self::Files(_)
            | Self::McpSource(_)
            | Self::HooksEncode(_)
            | Self::HooksBound => ExitClass::Usage,
            Self::FileReader(_) | Self::HookReader(_) | Self::McpReader(_) => ExitClass::Output,
            Self::Discovery(_) => ExitClass::Discovery,
            Self::Client(_) | Self::McpConfiguration(_) => ExitClass::Protocol,
            Self::HooksRequest(source) | Self::McpList(source) | Self::McpAdd { source, .. } => {
                source.exit_class()
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("import working directory is unavailable")]
    ImportWorkingDirectoryUnavailable(#[source] std::io::Error),
    #[error("import directory cannot be resolved")]
    ResolveImportDirectory(#[source] std::io::Error),
    #[error("this import kind requires the running service")]
    ImportKindRequiresRunningService,
    #[error("import home directory is unavailable")]
    ImportHomeDirectoryUnavailable,
    #[error("import home directory must be absolute")]
    RelativeImportHomeDirectory,
    #[error("skill has no directory")]
    MissingSkillDirectory,
    #[error("skill escaped its source root")]
    SkillEscapedSourceRoot(#[source] std::path::StripPrefixError),
    #[error("Codex SKILL.md must live in a named skill directory")]
    UnnamedCodexSkillDirectory,
    #[error("import working directory unavailable")]
    CurrentDirectoryUnavailable(#[source] std::io::Error),
    #[error("hook working directory cannot be resolved")]
    ResolveHookWorkingDirectory(#[source] std::io::Error),
    #[error("Claude settings contain invalid JSON")]
    ClaudeSettingsContainInvalidJson(#[source] serde_json::Error),
    #[error("Claude settings must be a JSON object")]
    ClaudeSettingsNotJsonObject,
    #[error("disableAllHooks must be boolean")]
    DisableAllHooksNotBoolean,
    #[error("hooks must be an event object")]
    HooksNotEventObject,
    #[error("hook event must contain groups")]
    HookEventGroupsNotArray,
    #[error("hook event group is malformed")]
    HookEventGroupMalformed,
    #[error("source exceeds 32 hook events")]
    SourceExceedsHookEvents,
    #[error("hook groups must be an array")]
    HookGroupsNotArray,
    #[error("malformed instruction @import; use @relative/path on its own line")]
    MalformedInstructionImport,
    #[error("instruction import escapes its root")]
    InstructionImportEscapesRoot,
    #[error("instruction path must be absolute")]
    RelativeInstructionPath,
    #[error("instruction path must be absolute and at most 4096 bytes")]
    InvalidInstructionPath,
    #[error("instruction path exceeds 256 components")]
    InstructionPathExceedsComponents,
    #[error("instruction filesystem root is unresolved")]
    InstructionFilesystemRootUnresolved(#[source] std::io::Error),
    #[error("instruction import escapes its filesystem root")]
    InstructionImportEscapesFilesystemRoot,
    #[error("instruction parent is unreadable")]
    InstructionParentUnreadable(#[source] std::io::Error),
    #[error("instruction parent is not a directory")]
    InstructionParentNotDirectory,
    #[error("instruction component exists but cannot be resolved")]
    UnresolvedExistingInstructionComponent,
    #[error("instruction path is unreadable or unresolved")]
    InstructionPathUnreadableUnresolved(#[source] std::io::Error),
    #[error("instruction reference traverses a missing, unplanned directory")]
    UnplannedInstructionDirectory,
    #[error("instruction plan exceeds 4096 parent directories")]
    InstructionPlanExceedsParentDirectories,
    #[error("instruction import missing or unresolved: {path}")]
    InstructionImportMissingUnresolved {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("instruction import escapes its native scope")]
    InstructionImportEscapesNativeScope,
    #[error("instruction import disappeared")]
    InstructionImportDisappeared,
    #[error("instruction source exceeds 64 KiB")]
    InstructionSourceTooLarge,
    #[error("instruction graph exceeds 16 active files or 64 source occurrences")]
    InstructionGraphFileLimitExceeded,
    #[error("instruction source has no parent")]
    MissingInstructionSourceParent,
    #[error("instruction imports contain a cycle")]
    InstructionImportsContainCycle,
    #[error("instruction graph input exceeds 1 MiB")]
    InstructionGraphInputTooLarge,
    #[error("expanded instruction source including headings exceeds 64 KiB")]
    ExpandedInstructionSourceTooLarge,
    #[error("rule is empty")]
    RuleEmpty,
    #[error("scoped rule has no frontmatter")]
    MissingScopedRuleFrontmatter,
    #[error("scoped rule frontmatter has no closing delimiter")]
    MissingScopedRuleFrontmatterDelimiter,
    #[error("instruction source exceeds the native 64 KiB bound")]
    InstructionSourceExceedsNativeKiB,
    #[error("instruction source is not UTF-8")]
    InstructionSourceNotUtf8(#[source] std::str::Utf8Error),
    #[error("instruction escaped its scope")]
    InstructionEscapedScope(#[source] std::path::StripPrefixError),
    #[error("rule disappeared")]
    RuleDisappeared,
    #[error("rule is not UTF-8")]
    RuleNotUtf8(#[source] std::str::Utf8Error),
    #[error("rule escaped its source")]
    RuleEscapedSource(#[source] std::path::StripPrefixError),
    #[error("rule filename missing")]
    RuleFilenameMissing,
    #[error("rule has no parent")]
    MissingRuleParent,
    #[error("rebased rule exceeds the native 64 KiB bound")]
    RebasedRuleTooLarge,
    #[error("rule escaped scope")]
    RuleEscapedScope(#[source] std::path::StripPrefixError),
    #[error("instruction imports exceed 16 active files")]
    InstructionImportsExceedActiveFiles,
    #[error("global instruction import is missing")]
    GlobalInstructionImportMissing(#[source] std::io::Error),
    #[error("global instruction root is unavailable")]
    GlobalInstructionRootUnavailable(#[source] std::io::Error),
    #[error("global instruction import escapes its source configuration directory")]
    GlobalInstructionImportEscapesSource(#[source] std::path::StripPrefixError),
    #[error("global instruction imports contain a cycle")]
    GlobalInstructionImportsContainCycle,
    #[error("global instruction import disappeared")]
    GlobalInstructionImportDisappeared,
    #[error("instruction imports exceed 64 source occurrences or 1 MiB")]
    InstructionImportsExceedSourceOccurrences,
    #[error("global instruction import is not UTF-8")]
    GlobalInstructionImportNotUtf8(#[source] std::str::Utf8Error),
    #[error("mirrored instruction has no parent")]
    MissingMirroredInstructionParent,
    #[error("instruction import has no parent")]
    MissingInstructionImportParent,
    #[error("instruction reference has no shared root")]
    MissingInstructionReferenceSharedRoot,
    #[error("instruction reference path is not UTF-8")]
    InstructionReferencePathNotUtf8,
    #[error("instruction reference cannot be represented by native @path grammar")]
    UnrepresentableInstructionReference,
    #[error("import config directory must be absolute")]
    RelativeImportConfigDirectory,
    #[error("rule has no directory")]
    MissingRuleDirectory,
    #[error("native rule directory is unreadable")]
    NativeRuleDirectoryUnreadable(#[source] std::io::Error),
    #[error("native rule directory entry is unreadable")]
    NativeRuleDirectoryEntryUnreadable(#[source] std::io::Error),
    #[error("post-import native rules exceed 256 directory entries")]
    PostImportNativeRuleDirectoryLimitExceeded,
    #[error("post-import native rules exceed 64 Markdown files")]
    PostImportNativeRuleFileLimitExceeded,
    #[error("existing native rule is unresolved")]
    ExistingNativeRuleUnresolved(#[source] std::io::Error),
    #[error("existing native rule escapes its scope")]
    ExistingNativeRuleEscapesScope,
    #[error("existing native rule disappeared")]
    ExistingNativeRuleDisappeared,
    #[error("post-import native rule source input exceeds 1 MiB")]
    PostImportNativeRuleSourceTooLarge,
    #[error("native rule is not UTF-8")]
    NativeRuleNotUtf8(#[source] std::str::Utf8Error),
    #[error("native scoped rule requires paths or globs frontmatter")]
    NativeScopedRuleRequiresPaths,
    #[error("post-import scoped rules can exceed the native 64 KiB combined-read bound; split the import")]
    PostImportScopedRulesTooLarge,
    #[error("cannot inspect {path}")]
    Inspect {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("source parent is not a stable regular directory: {path}")]
    UnstableSourceParent {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot acquire regular source {path}")]
    AcquireRegularSource {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot inspect opened import source")]
    InspectOpenedImportSource(#[source] std::io::Error),
    #[error("source is not a regular file: {0}")]
    NonregularSource(String),
    #[error("cannot read {path}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("source exceeds 1 MiB: {0}")]
    SourceTooLarge(String),
    #[error("import exceeds 2048 entries")]
    ImportEntryLimitExceeded,
    #[error("import destination exceeds 4096 bytes")]
    ImportDestinationExceedsBytes,
    #[error("import exceeds 16 MiB")]
    ImportTooLarge,
    #[error("skill source escaped its root")]
    SkillSourceEscapedRoot(#[source] std::path::StripPrefixError),
    #[error("skill source disappeared")]
    SkillSourceDisappeared,
    #[error("skill source metadata is unreadable")]
    SkillSourceMetadataUnreadable(#[source] std::io::Error),
    #[error("instruction import exceeds 64 rules and two ambient roots")]
    InstructionRuleOrAmbientRootLimitExceeded,
    #[error("cannot acquire skill destination parent")]
    AcquireSkillDestinationParent(#[source] std::io::Error),
    #[error("skill destination appeared or could not be created: {path}; nothing overwritten")]
    SkillDestinationUnavailable {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("destination parent changed or is not a stable directory: {path}")]
    UnstableDestinationParent {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("destination appeared or its parent changed: {path}; earlier files may have been imported; nothing overwritten")]
    DestinationAppearedParentChanged {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot retain skill executable permission")]
    RetainSkillExecutablePermission(#[source] std::io::Error),
    #[error("write failed: {path}; inspect the partial import before retrying")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("import source metadata is unreadable")]
    ImportSourceMetadataUnreadable(#[source] std::io::Error),
    #[error("linked source refused: {0}")]
    LinkedSourceRefused(String),
    #[error("import source is not a bounded regular tree")]
    InvalidImportSourceTree,
    #[error("import source directory is unreadable")]
    ImportSourceDirectoryUnreadable(#[source] std::io::Error),
    #[error("import scan exceeds 2048 entries")]
    ImportScanExceedsEntries,
    #[error("import directory entry is unreadable")]
    ImportDirectoryEntryUnreadable(#[source] std::io::Error),
    #[error("rule frontmatter exceeds 32 KiB")]
    RuleFrontmatterTooLarge,
    #[error("rule frontmatter has no closing delimiter")]
    MissingRuleFrontmatterDelimiter,
    #[error("rule frontmatter is malformed")]
    RuleFrontmatterMalformed(#[source] yaml_rust2::scanner::ScanError),
    #[error("rule frontmatter aliases are not supported")]
    UnsupportedRuleFrontmatterAlias,
    #[error("rule frontmatter exceeds depth 16")]
    RuleFrontmatterExceedsDepth,
    #[error("invalid rule frontmatter depth")]
    InvalidRuleFrontmatterDepth,
    #[error("rule frontmatter exceeds 2048 parser events")]
    RuleFrontmatterExceedsParserEvents,
    #[error("rule frontmatter is malformed or repeats a key")]
    RuleFrontmatterMalformedRepeatsKey(#[source] yaml_rust2::scanner::ScanError),
    #[error("rule frontmatter must contain one mapping")]
    ExpectedSingleRuleFrontmatterMapping,
    #[error("rule frontmatter mapping is absent")]
    RuleFrontmatterMappingAbsent,
    #[error("rule frontmatter must be a mapping")]
    ExpectedRuleFrontmatterMapping,
    #[error("Claude agent frontmatter is missing")]
    ClaudeAgentFrontmatterMissing,
    #[error("Claude agent name is missing")]
    ClaudeAgentNameMissing,
    #[error("Claude agent name must be nonempty, bounded and contain no controls")]
    InvalidClaudeAgentName,
    #[error("rule cannot declare both paths and globs")]
    ConflictingRulePathsAndGlobs,
    #[error("rule patterns must be strings")]
    RulePatternsNotStrings,
    #[error("rule paths must be a string or nonempty string list")]
    InvalidRulePaths,
    #[error(
        "rule patterns must be 1..64 relative forward-slash patterns, each at most 1024 bytes"
    )]
    InvalidRulePatterns,
    #[error("rule glob is malformed")]
    RuleGlobMalformed(#[source] globset::Error),
    #[error("{0}")]
    Discovery(#[source] crate::DiscoveryError),
    #[error("{0}")]
    Client(#[source] crate::ApiClientError),
    #[error("agent roster has no rows")]
    EmptyAgentRoster,
    #[error("Claude agent disappeared")]
    ClaudeAgentDisappeared,
    #[error("Claude agent is not UTF-8")]
    ClaudeAgentNotUtf8(#[source] std::str::Utf8Error),
    #[error("{0} is not offered with a verified source by this server's native agent loader; no agent files copied")]
    UnverifiedAgentSource(String),
}

#[cfg(test)]
impl From<MigrationError> for String {
    fn from(error: MigrationError) -> Self {
        error.to_string()
    }
}
