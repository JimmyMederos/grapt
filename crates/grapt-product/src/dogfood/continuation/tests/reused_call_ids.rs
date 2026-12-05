//! A Session recorded before attempts renamed a reused provider call id
//! holds that id twice. Its next request replays each call with its own
//! output instead of refusing every later turn.
use super::sustained_defects::product_plan;
use super::*;
use grapt_provider::{CodexInputItem, ProviderRequest};
use grapt_runtime::AttemptPlan;

impl Fixture {
    /// One settled local call under `call` in Step `step`, recorded as an
    /// attempt recorded it before reused ids were renamed.
    async fn record_raw_call(
        &self,
        step: u32,
        call: &ToolCallId,
        output: &[u8],
    ) -> Result<(), String> {
        let attempt = PhysicalAttemptId::new(format!("pat_reused_{step}")).ok_or("attempt")?;
        let mut owner = DurableAttemptOwner::elect_owned(
            self.inbox()?.clone(),
            open_artifacts(&self.artifact_root)?,
            Arc::new(FixedClock),
            Arc::new(CountingIds(AtomicU64::new(u64::from(step) << 16))),
            NoLiveSubscribers,
            self.session.clone(),
            StepNumber::new(step).ok_or("step")?,
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
        let facts = [
            DurableFact::AttemptStarted { attempt },
            DurableFact::Fragment {
                fragment: Box::new(AttemptFragment::ToolCalled {
                    call: call.clone(),
                    tool: READ_TOOL.to_owned(),
                    input: r#"{"path":"fixture.txt"}"#.to_owned(),
                    execution: ToolExecution::Local,
                    state: AdapterState::none(),
                }),
            },
        ];
        for fact in facts {
            owner.commit(fact).await.map_err(|error| error.reason)?;
        }
        let (event, permission) = (format!("evt_reused_{step}"), format!("per_reused_{step}"));
        self.ask_permission_for(&event, &permission, call, "read")?;
        let (_, output) = self.capture_output(output)?;
        let facts = [
            DurableFact::ToolTerminal {
                call: call.clone(),
                outcome: ToolTerminalOutcome::Completed {
                    output: Some(output),
                },
            },
            DurableFact::StepEnded {
                finish: FinishReason::ToolCalls,
            },
        ];
        for fact in facts {
            owner.commit(fact).await.map_err(|error| error.reason)?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_provider_id_recorded_twice_replays_each_call_with_its_own_output() -> Result<(), String>
{
    let fixture = Fixture::new("reused-call-ids")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "read twice",
    )?;
    let call = ToolCallId::new("call_0").ok_or("call")?;
    fixture.record_raw_call(1, &call, b"first output").await?;
    fixture.record_raw_call(2, &call, b"second output").await?;
    let mut plan = product_plan(&fixture, fixture.input.clone(), "read twice")?;
    let request = plan
        .plan(
            StepNumber::new(3).ok_or("step")?,
            1,
            grapt_runtime::HistoryGeneration::new(1),
        )
        .map_err(|error| error.detail)?
        .request;
    let ProviderRequest::ChatGptCodex(request) = request else {
        return Err("the plan chose another family".into());
    };
    let calls: Vec<_> = request
        .input
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::ToolCall { call, .. } => Some(call.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2, "both calls replay: {calls:?}");
    assert_ne!(calls[0], calls[1], "the replayed calls share one identity");
    for (call, expected) in calls.iter().zip(["first output", "second output"]) {
        let outputs: Vec<_> = request
            .input
            .iter()
            .filter_map(|item| match item {
                CodexInputItem::ToolOutput {
                    call: answered,
                    output,
                    ..
                } if answered == call => Some(output.as_str().to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(outputs.len(), 1, "{call} has one output: {outputs:?}");
        assert!(
            outputs[0].contains(expected),
            "{call} paired with {outputs:?}"
        );
    }
    Ok(())
}
