//! A published failure needs no fallback invalidation; its public text is unchanged.
use crate::execution_types::ExecutionRefusal;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExecutionFailure {
    #[error("{0}")]
    Published(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Unpublished(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl From<ExecutionRefusal> for ExecutionFailure {
    fn from(error: ExecutionRefusal) -> Self {
        match error {
            ExecutionRefusal::PublishedFailure(_) => Self::Published(Box::new(error)),
            ExecutionRefusal::Compose(_)
            | ExecutionRefusal::ComposeSource(_)
            | ExecutionRefusal::Run(_)
            | ExecutionRefusal::RunSource(_) => Self::Unpublished(Box::new(error)),
        }
    }
}

impl ExecutionFailure {
    pub(crate) fn into_reason(self) -> String {
        self.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{ExecutionFailure, ExecutionRefusal};
    use std::error::Error;

    #[test]
    fn publication_status_preserves_the_started_error_text_and_source() -> Result<(), Box<dyn Error>>
    {
        let session: grapt_types::SessionId = "ses_published_failure".parse()?;
        let coordinator = grapt_runtime::CoordinatorError::Run {
            session: session.to_string(),
            reason: "provider refused".into(),
        };
        for published in [false, true] {
            let refusal = ExecutionRefusal::settled_run(coordinator.clone(), published);
            let failure = ExecutionFailure::from(refusal);
            assert_eq!(matches!(failure, ExecutionFailure::Published(_)), published);
            assert_eq!(
                failure
                    .source()
                    .and_then(Error::source)
                    .and_then(|cause| cause.downcast_ref()),
                Some(&coordinator),
            );
            assert_eq!(
                failure.into_reason(),
                "live provider execution refused: run failed for ses_published_failure: provider refused",
            );
        }
        Ok(())
    }
}
