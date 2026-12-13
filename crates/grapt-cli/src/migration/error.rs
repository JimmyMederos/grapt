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
    McpSource(#[source] super::McpImportError),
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
    /// A filesystem step that failed, named by what it was doing.
    #[error("{context}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
    /// An import source, destination or scan outside its bounds.
    #[error("import {0}")]
    Import(&'static str),
    /// A skill import outside its source or destination.
    #[error("skill {0}")]
    Skill(&'static str),
    /// A path that left the root it was read below.
    #[error("{context}")]
    Escaped {
        context: &'static str,
        #[source]
        source: std::path::StripPrefixError,
    },
    /// Claude settings or agents import cannot read as recorded.
    #[error("Claude {0}")]
    Claude(&'static str),
    /// Hook configuration import cannot read as recorded.
    #[error("hook {0}")]
    Hook(&'static str),
    /// An instruction source or import outside what import carries.
    #[error("instruction {0}")]
    Instruction(&'static str),
    /// A rule whose source or frontmatter import refuses.
    #[error("rule {0}")]
    Rule(&'static str),
    /// A scoped rule without the frontmatter it needs.
    #[error("scoped rule {0}")]
    ScopedRule(&'static str),
    /// Source text that is not UTF-8.
    #[error("{what} is not UTF-8")]
    NotUtf8 {
        what: &'static str,
        #[source]
        source: std::str::Utf8Error,
    },
    /// A global instruction import outside what import carries.
    #[error("global instruction {0}")]
    GlobalInstruction(&'static str),
    /// Native rules the import would leave past their bounds.
    #[error("post-import {0}")]
    PostImport(&'static str),
    /// A native rule already in place that import cannot reconcile.
    #[error("existing native rule {0}")]
    ExistingNativeRule(&'static str),
    /// A native rule or directory import cannot read as recorded.
    #[error("native {0}")]
    Native(&'static str),
    #[error("this import kind requires the running service")]
    ImportKindRequiresRunningService,
    #[error("Codex SKILL.md must live in a named skill directory")]
    UnnamedCodexSkillDirectory,
    #[error("Claude settings contain invalid JSON")]
    ClaudeSettingsContainInvalidJson(#[source] serde_json::Error),
    #[error("disableAllHooks must be boolean")]
    DisableAllHooksNotBoolean,
    #[error("hooks must be an event object")]
    HooksNotEventObject,
    #[error("source exceeds 32 hook events")]
    SourceExceedsHookEvents,
    #[error("malformed instruction @import; use @relative/path on its own line")]
    MalformedInstructionImport,
    #[error("instruction import missing or unresolved: {path}")]
    InstructionImportMissingUnresolved {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("expanded instruction source including headings exceeds 64 KiB")]
    ExpandedInstructionSourceTooLarge,
    #[error("rebased rule exceeds the native 64 KiB bound")]
    RebasedRuleTooLarge,
    #[error("mirrored instruction has no parent")]
    MissingMirroredInstructionParent,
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
    #[error("write failed: {path}; inspect the partial import before retrying")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("linked source refused: {0}")]
    LinkedSourceRefused(String),
    #[error("rule frontmatter is malformed")]
    RuleFrontmatterMalformed(#[source] yaml_rust2::scanner::ScanError),
    #[error("invalid rule frontmatter depth")]
    InvalidRuleFrontmatterDepth,
    #[error("rule frontmatter is malformed or repeats a key")]
    RuleFrontmatterMalformedRepeatsKey(#[source] yaml_rust2::scanner::ScanError),
    #[error("rule glob is malformed")]
    RuleGlobMalformed(#[source] globset::Error),
    #[error("{0}")]
    Discovery(#[source] crate::DiscoveryError),
    #[error("{0}")]
    Client(#[source] crate::ApiClientError),
    #[error("agent roster has no rows")]
    EmptyAgentRoster,
    #[error("{0} is not offered with a verified source by this server's native agent loader; no agent files copied")]
    UnverifiedAgentSource(String),
    #[error("post-import scoped rules can exceed the native 64 KiB combined-read bound; split the import")]
    PostImportScopedRulesTooLarge,
}

impl MigrationError {
    /// The `Io` refusal for `map_err`, naming its context.
    pub(crate) fn io(context: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io { context, source }
    }

    /// The `Escaped` refusal for `map_err`, naming its context.
    pub(crate) fn escaped(
        context: &'static str,
    ) -> impl FnOnce(std::path::StripPrefixError) -> Self {
        move |source| Self::Escaped { context, source }
    }

    /// The `NotUtf8` refusal for `map_err`, naming its what.
    pub(crate) fn not_utf8(what: &'static str) -> impl FnOnce(std::str::Utf8Error) -> Self {
        move |source| Self::NotUtf8 { what, source }
    }
}

#[cfg(test)]
impl From<MigrationError> for String {
    fn from(error: MigrationError) -> Self {
        error.to_string()
    }
}
