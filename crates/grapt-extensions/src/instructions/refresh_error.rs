//! Refresh classification before human-readable details are rendered, plus
//! typed instruction discovery and epoch preparation errors.
use grapt_session::instruction::InstructionError;
use std::fmt;
use std::path::PathBuf;

use super::EPOCH_CONTEXT_BOUND;

#[derive(Debug, thiserror::Error)]
pub enum InstructionsError {
    #[error("instruction source key invalid")]
    InvalidKey,
    #[error("{0}")]
    PathBound(#[from] grapt_config::BoundRefusal),
    #[error("{0}")]
    SourcePath(#[from] grapt_config::PathRefusal),
    #[error("instruction source resolves outside the directory it governs")]
    OutsideScope,
    #[error("instruction source {} resolves outside the directory it governs", .0.display())]
    SourceOutsideScope(PathBuf),
    #[error("instruction source must not be a symlink")]
    Symlink,
    #[error("instruction source cannot be resolved: {0}")]
    Resolve(#[source] std::io::Error),
    #[error("instruction source is unreadable: {0}")]
    Unreadable(#[source] std::io::Error),
    #[error("instruction source is present but cannot be resolved")]
    PresentUnresolvable,
    #[error("instruction source metadata is unreadable: {0}")]
    MetadataUnreadable(#[source] std::io::Error),
    #[cfg(target_os = "linux")]
    #[error("instruction source metadata is unreadable: {0}")]
    SandboxMetadata(#[source] grapt_sandbox::SandboxError),
    #[error("instruction source is not a bounded regular file")]
    NotRegularFile,
    #[error("instruction source is not a bounded regular file: exceeds its file bound")]
    FileBound,
    #[error("instruction source is not UTF-8")]
    NotUtf8,
    #[error("malformed instruction @import in {}: use @relative/path on its own line", .0.display())]
    MalformedImport(PathBuf),
    #[error("instruction import has no parent")]
    ImportNoParent,
    #[error("instruction import graph exceeds 16 levels or 64 source occurrences")]
    ImportGraphBound,
    #[error("instruction import {0} is missing")]
    ImportMissing(String),
    #[error("instruction import cycle at {}", .0.display())]
    ImportCycle(PathBuf),
    #[error("instruction import input exceeds 1 MiB")]
    ImportInputBound,
    #[error("expanded instruction source exceeds 64 KiB")]
    ExpandedBound,
    #[error("project root cannot be resolved: {0}")]
    ProjectRootResolve(#[source] std::io::Error),
    #[error("instruction discovery exceeds 64 paths")]
    DiscoveryPathBound,
    #[error("ambient instructions exceed 1 MiB")]
    AmbientBound,
    #[error("rule directory metadata: {0}")]
    RuleDirMetadata(#[source] std::io::Error),
    #[error("rule directory scan: {0}")]
    RuleDirScan(#[source] std::io::Error),
    #[error("{0}")]
    RuleDirEntry(#[source] std::io::Error),
    #[error("rule discovery exceeds 256 directory entries")]
    RuleEntriesBound,
    #[error("rule discovery exceeds 64 Markdown files")]
    RuleFilesBound,
    #[error("discovered rule is missing")]
    RuleMissing,
    #[error("rule source input exceeds 1 MiB")]
    RuleInputBound,
    #[error("{0}")]
    RuleFrontmatter(#[from] crate::catalog_markdown::ParseError),
    #[error("rule frontmatter cannot contain both paths and globs")]
    RuleBothPathsAndGlobs,
    #[error("rule patterns must contain strings")]
    RulePatternNotString,
    #[error("rule frontmatter requires paths or globs: a string or nonempty string list")]
    RuleMissingPatterns,
    #[error("rule patterns must contain 1 to 64 patterns")]
    RulePatternsBound,
    #[error("rule glob must be a relative, forward-slash pattern of at most 1024 bytes")]
    RuleGlobInvalid,
    #[error("rule glob is malformed")]
    RuleGlobMalformed,
    #[error("MCP tool epoch exceeds its tool bound")]
    ToolEpochCountBound,
    #[error("{0}")]
    ToolEpochJson(#[from] serde_json::Error),
    #[error("MCP tool epoch exceeds 1 MiB")]
    ToolEpochSizeBound,
    #[error("stored MCP tool epoch exceeds 1 MiB")]
    StoredToolEpochSizeBound,
    #[error("stored MCP tool epoch is malformed")]
    StoredToolEpochMalformed,
    #[error("stored MCP tool epoch exceeds its tool bound")]
    StoredToolEpochCountBound,
    #[error("instruction size overflow")]
    SizeOverflow,
    #[error("effective instructions exceed 1 MiB")]
    EffectiveBound,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RefreshError {
    EpochCapacity,
    Failed(String),
}

impl RefreshError {
    pub fn compaction_trigger(&self) -> Option<grapt_types::CompactionTrigger> {
        matches!(self, Self::EpochCapacity)
            .then_some(grapt_types::CompactionTrigger::StructuralBound)
    }

    pub fn history(error: InstructionError) -> Self {
        match error {
            InstructionError::EntryBound {
                bound: "instruction epoch request bytes",
            } => Self::EpochCapacity,
            error @ (InstructionError::EntryBound { .. }
            | InstructionError::Sqlite(_)
            | InstructionError::Store(_)
            | InstructionError::Decode(_)
            | InstructionError::Corruption { .. }
            | InstructionError::CacheJson { .. }
            | InstructionError::CacheHash { .. }
            | InstructionError::RequestBlobHash(_)
            | InstructionError::BlobUtf8 { .. }
            | InstructionError::CorruptIdentity { .. }
            | InstructionError::CompactionPayload(_)
            | InstructionError::RevertPayload(_)
            | InstructionError::InitialIncomplete { .. }
            | InstructionError::DuplicateObservation { .. }
            | InstructionError::DuplicateRequired { .. }
            | InstructionError::UnsupportedVersion { .. }
            | InstructionError::TimeRegression { .. }
            | InstructionError::Delta(_)
            | InstructionError::ForkBoundary(_)
            | InstructionError::ForkLineage(_)) => Self::Failed(error.to_string()),
        }
    }
}

impl fmt::Display for RefreshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EpochCapacity => EPOCH_CONTEXT_BOUND,
            Self::Failed(detail) => detail,
        })
    }
}

impl std::error::Error for RefreshError {}

impl From<InstructionError> for RefreshError {
    fn from(error: InstructionError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<InstructionsError> for RefreshError {
    fn from(error: InstructionsError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<String> for RefreshError {
    fn from(detail: String) -> Self {
        Self::Failed(detail)
    }
}

impl From<&str> for RefreshError {
    fn from(detail: &str) -> Self {
        Self::Failed(detail.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_typed_epoch_capacity_requests_compaction() {
        let error = RefreshError::history(InstructionError::EntryBound {
            bound: "instruction epoch request bytes",
        });
        assert_eq!(
            error.compaction_trigger(),
            Some(grapt_types::CompactionTrigger::StructuralBound)
        );
        assert_eq!(error.to_string(), EPOCH_CONTEXT_BOUND);
        for error in [
            RefreshError::from(EPOCH_CONTEXT_BOUND),
            RefreshError::history(InstructionError::EntryBound {
                bound: "instruction request history",
            }),
        ] {
            assert_eq!(error.compaction_trigger(), None);
        }
    }
}
