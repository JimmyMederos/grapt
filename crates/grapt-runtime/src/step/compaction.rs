use super::*;

/// A deferred policy ceiling leaves the current history untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionOutcome {
    Reload,
    Deferred,
}

pub(super) async fn compact_and_reload<H: HistorySource>(
    history: &mut H,
    context: CompactionContext,
) -> Result<Option<HistoryGeneration>, StepFailure> {
    let generation = context.generation;
    match history.compact_with(context).await {
        Err(by) => {
            return Err(StepFailure::new(
                StepTerminalReason::Interrupted { by },
                "interrupted during compaction",
            ))
        }
        Ok(Err(error)) => return Err(error.into_terminal()),
        Ok(Ok(CompactionOutcome::Deferred)) => return Ok(None),
        Ok(Ok(CompactionOutcome::Reload)) => {}
    }
    let next = history.reload().map_err(|error| {
        StepFailure::new(
            StepTerminalReason::ContextFailure {
                failure: ContextFailure::CompactionFailed,
            },
            error.reason,
        )
    })?;
    if next <= generation {
        return Err(StepFailure::new(
            StepTerminalReason::ContextFailure {
                failure: ContextFailure::CompactionNoProgress,
            },
            format!(
                "reload returned generation {} which does not advance past {}",
                next.value(),
                generation.value()
            ),
        ));
    }
    Ok(Some(next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn no_progress_keeps_its_source_in_the_step_report() {
        let cause = std::io::Error::other("summary cannot advance");
        let failure = CompactionFailure::no_progress_source(cause).into_terminal();
        let reason = StepTerminalReason::ContextFailure {
            failure: ContextFailure::CompactionNoProgress,
        };
        assert_eq!(failure.reason(), &reason);
        assert_eq!(failure.detail().as_str(), "summary cannot advance");
        let source = failure.source().and_then(Error::source);
        assert!(source.is_some_and(|cause| cause.is::<std::io::Error>()));
    }
}
