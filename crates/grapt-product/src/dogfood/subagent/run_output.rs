//! Child output belongs to an exact closed execution, including fast runs.
use super::*;
use grapt_types::ExecutionId;

pub(in crate::dogfood) fn child_output_for_execution(
    application: &ServerApplication,
    child: &SessionId,
    execution: &ExecutionId,
) -> Result<String, ChildOutcome> {
    // The parent's tool result waits on this read: it takes the writer,
    // never a pooled reader.
    let (owner, closed) = (child.clone(), execution.clone());
    let observations = application
        .inbox_gateway()
        .exclusive_blocking(move |inbox| {
            grapt_session::execution::read(inbox.store().connection(), &owner, &closed)
        })
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?;
    let [started, terminal] = observations.as_slice() else {
        return Err(ChildOutcome::Failed(
            "the child has no closed execution observation".into(),
        ));
    };
    if terminal.outcome == Some(grapt_session::execution::Outcome::Interrupted) {
        return Err(ChildOutcome::Cancelled(
            "the child execution was interrupted".into(),
        ));
    }
    let candidate = message_history(application, child)?
        .into_iter()
        .rfind(|message| {
            message.opened_at_seq > started.position.seq
                && message.opened_at_seq < terminal.position.seq
        });
    if let Some(grapt_session::StepTerminal::Failed { reason }) = candidate
        .as_ref()
        .and_then(|message| message.terminal.as_ref())
    {
        let detail = format!("the child did not succeed: {reason:?}");
        return Err(
            if matches!(reason, grapt_types::StepTerminalReason::Interrupted { .. }) {
                ChildOutcome::Cancelled(detail)
            } else {
                ChildOutcome::Failed(detail)
            },
        );
    }
    match terminal.outcome {
        Some(grapt_session::execution::Outcome::Succeeded) => {}
        Some(grapt_session::execution::Outcome::Interrupted) => {
            return Err(ChildOutcome::Cancelled(
                "the child execution was interrupted".into(),
            ))
        }
        Some(grapt_session::execution::Outcome::Failed) => {
            return Err(ChildOutcome::Failed(
                terminal
                    .failure
                    .as_ref()
                    .map_or("the child execution failed", |failure| {
                        failure.message.as_str()
                    })
                    .to_owned(),
            ))
        }
        None => {
            return Err(ChildOutcome::Failed(
                "the child execution never settled".into(),
            ))
        }
    }
    let candidate = candidate.ok_or_else(|| {
        ChildOutcome::Failed("the child opened no Step in its own execution".into())
    })?;
    if !matches!(
        &candidate.terminal,
        Some(grapt_session::StepTerminal::Ended { .. })
    ) {
        return Err(ChildOutcome::Failed(
            "the child's final Step did not end successfully".into(),
        ));
    }
    let rendered = application
        .assistant_json(child, &candidate)
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?;
    let value = serde_json::from_str(&rendered)
        .map_err(|error| ChildOutcome::Failed(format!("child answer: {error}")))?;
    Ok(assistant_text(&value))
}

/// Initial child admission can fail before it opens an assistant Step. Preserve
/// the closed, public capacity diagnosis so the parent can resume that child.
/// An initial child accepts one prompt; the admission floor excludes old rows.
pub(super) fn capacity_failure_after_admission(
    application: &ServerApplication,
    child: &SessionId,
    admitted_seq: u64,
) -> Result<Option<String>, ChildOutcome> {
    let owner = child.clone();
    let failures = application
        .inbox_gateway()
        .exclusive_blocking(move |inbox| {
            grapt_session::execution::failures(inbox.store().connection(), &owner)
        })
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?;
    Ok(failures
        .into_iter()
        .rev()
        .filter(|row| row.position.seq > admitted_seq)
        .filter_map(|row| row.failure)
        .find(|failure| matches!(failure.name.as_str(), "ProviderCapacity" | "ContextLimit"))
        .map(|failure| failure.message))
}

/// `child`'s assistant messages, read on the writer for the same reason as
/// its observations.
fn message_history(
    application: &ServerApplication,
    child: &SessionId,
) -> Result<Vec<grapt_session::AssistantMessage>, ChildOutcome> {
    let (clock, ids, owner) = (
        Arc::clone(&application.clock),
        Arc::clone(&application.ids),
        child.clone(),
    );
    application
        .inbox_gateway()
        .exclusive_blocking(move |inbox| {
            let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*ids);
            grapt_runtime::SessionPorts::new(inbox, &authorities)
                .history(&owner)
                .map_err(|error| error.to_string())
        })
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?
        .map_err(ChildOutcome::Failed)
}
