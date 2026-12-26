use super::*;

/// Checked on actual ProductPlan assemblies, not historical inspection reads.
pub(crate) fn assert_coding_final_turn(input: &[CodexInputItem]) {
    assert!(
        matches!(
            input.last(),
            Some(
                CodexInputItem::ToolOutput { .. }
                    | CodexInputItem::ImageToolOutput { .. }
                    | CodexInputItem::ImageUser { .. }
            )
        ) || matches!(input.last(), Some(CodexInputItem::Message(message))
            if message.role != MessageRole::Assistant),
        "coding request must end in user, tool or instruction content, never assistant prefill"
    );
}

type Owner = DurableAttemptOwner<'static, FilesystemArtifactStore, NoLiveSubscribers>;

async fn owner(fixture: &Fixture, step: u32) -> Result<Owner, String> {
    let mut owner = fixture
        .elect(step, CountingIds(AtomicU64::new(u64::from(step) * 10_000)))
        .await?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new(format!("response-{step}")).ok_or("attempt")?,
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(owner)
}

async fn text(owner: &mut Owner, close: bool) -> Result<(), String> {
    let block = grapt_provider::BlockOrdinal::new(0);
    for held in [
        AttemptFragment::TextOpened {
            block,
            state: AdapterState::none(),
        },
        AttemptFragment::TextDelta {
            block,
            text: "response text".into(),
            state: AdapterState::none(),
        },
    ] {
        fragment(owner, held).await?;
    }
    if close {
        fragment(
            owner,
            AttemptFragment::TextClosed {
                block,
                state: AdapterState::none(),
            },
        )
        .await?;
    }
    Ok(())
}

async fn fragment(owner: &mut Owner, fragment: AttemptFragment) -> Result<(), String> {
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(fragment),
        })
        .await
        .map_err(|error| error.to_string())
}

async fn call(owner: &mut Owner, name: &str) -> Result<ToolCallId, String> {
    let call = ToolCallId::new(name).ok_or("call")?;
    fragment(
        owner,
        AttemptFragment::ToolCalled {
            call: call.clone(),
            tool: READ_TOOL.into(),
            input: "{}".into(),
            execution: ToolExecution::Local,
            state: AdapterState::none(),
        },
    )
    .await?;
    Ok(call)
}

async fn result(owner: &mut Owner, call: ToolCallId) -> Result<(), String> {
    owner
        .commit(DurableFact::ToolTerminal {
            call,
            outcome: ToolTerminalOutcome::Completed { output: None },
        })
        .await
        .map_err(|error| error.to_string())
}

#[path = "context_capacity.rs"]
mod context_capacity;
