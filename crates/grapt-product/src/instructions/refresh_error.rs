//! Refresh classification before human-readable details are rendered.
use grapt_session::instruction::InstructionError;
use std::fmt;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RefreshError {
    EpochCapacity,
    Failed(String),
}

impl RefreshError {
    pub(crate) fn compaction_trigger(&self) -> Option<grapt_types::CompactionTrigger> {
        matches!(self, Self::EpochCapacity)
            .then_some(grapt_types::CompactionTrigger::StructuralBound)
    }

    pub(super) fn history(error: InstructionError) -> Self {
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
            Self::EpochCapacity => crate::instructions::EPOCH_CONTEXT_BOUND,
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
        assert_eq!(error.to_string(), crate::instructions::EPOCH_CONTEXT_BOUND);
        for error in [
            RefreshError::from(crate::instructions::EPOCH_CONTEXT_BOUND),
            RefreshError::history(InstructionError::EntryBound {
                bound: "instruction request history",
            }),
        ] {
            assert_eq!(error.compaction_trigger(), None);
        }
    }
}
