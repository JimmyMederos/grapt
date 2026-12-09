//! A summary that cannot advance differs from an unreadable summary source.
use super::SummaryReadError;
use crate::dogfood::continuation::{context_error::ContextError, ReadFailure};

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum PreparationError {
    #[error("{0}")]
    NoProgress(#[source] NoProgress),
    #[error("{0}")]
    Failed(#[from] SummaryReadError),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum NoProgress {
    #[error("no complete history prefix fits the summary budget")]
    NoPrefix,
    #[error("{0}")]
    ContextCapacity(#[source] ContextError),
}

impl PreparationError {
    pub(super) fn no_prefix() -> Self {
        Self::NoProgress(NoProgress::NoPrefix)
    }

    pub(in crate::dogfood) fn into_failure(self) -> grapt_runtime::CompactionFailure {
        match self {
            Self::NoProgress(reason @ NoProgress::ContextCapacity(_)) => {
                grapt_runtime::CompactionFailure::no_progress_source(reason)
            }
            Self::NoProgress(reason @ NoProgress::NoPrefix) => {
                grapt_runtime::CompactionFailure::NoProgress {
                    reason: reason.to_string(),
                }
            }
            Self::Failed(reason) => grapt_runtime::CompactionFailure::failed_source(reason),
        }
    }
}

impl From<ContextError> for PreparationError {
    fn from(error: ContextError) -> Self {
        if error.capacity_bound().is_some() {
            Self::NoProgress(NoProgress::ContextCapacity(error))
        } else {
            Self::Failed(SummaryReadError::WindowUnreadable(error))
        }
    }
}

impl ReadFailure for PreparationError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::Failed(SummaryReadError::GatewayFailed(error))
    }
}

#[cfg(test)]
impl From<PreparationError> for String {
    fn from(error: PreparationError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_no_progress_preserves_the_capacity_coordinates() {
        use crate::dogfood::continuation::context_error::{Bound, Capacity, Unit};
        use std::error::Error;

        let error = PreparationError::from(ContextError::capacity(
            Bound::ResponseGroups,
            Unit::Items,
            5,
            4,
        ));
        let expected = error.to_string();
        let failure = error.into_failure();
        assert!(matches!(
            failure,
            grapt_runtime::CompactionFailure::NoProgressSource(_)
        ));
        assert_eq!(failure.to_string(), expected);
        let capacity = failure
            .source()
            .and_then(|reason| reason.downcast_ref::<NoProgress>())
            .and_then(Error::source)
            .and_then(|cause| cause.downcast_ref::<ContextError>())
            .and_then(ContextError::capacity_bound);
        assert_eq!(
            capacity,
            Some(Capacity {
                bound: Bound::ResponseGroups,
                unit: Unit::Items,
                observed: 5,
                limit: 4,
            })
        );
    }

    #[test]
    fn text_cannot_promote_a_source_failure_to_no_progress() {
        let error = PreparationError::no_prefix();
        let detail = error.to_string();
        assert!(matches!(
            error.into_failure(),
            grapt_runtime::CompactionFailure::NoProgress { .. }
        ));
        assert!(matches!(
            PreparationError::from(ContextError::from(detail)).into_failure(),
            grapt_runtime::CompactionFailure::SourceFailed(_)
        ));
    }
}
