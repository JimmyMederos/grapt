//! Provider silence ends at its terminal; owned tools retain their own bounds.
use super::*;
use crate::attempt_admission::tests::{admitted, attempt, InstantTools};
use grapt_provider::ToolExecution;

struct YieldingTools {
    delay: Duration,
    completed: Arc<AtomicUsize>,
}

impl ToolRunner for YieldingTools {
    fn run(
        &self,
        _call: ToolCallId,
        _tool: String,
        _input: crate::tool_protocol::BoundedToolInput,
    ) -> BoxFuture<'static, ToolOutcome> {
        let delay = self.delay;
        let completed = Arc::clone(&self.completed);
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            completed.fetch_add(1, Ordering::SeqCst);
            ToolOutcome::Completed { output: None }
        })
    }
}

pub(super) fn call(tool: &str) -> Result<AttemptFragment, &'static str> {
    Ok(AttemptFragment::ToolCalled {
        call: ToolCallId::new("call_rel14_wait").ok_or("fixture call identity")?,
        tool: tool.into(),
        input: "{}".into(),
        execution: ToolExecution::Local,
        state: AdapterState::none(),
    })
}

fn watchdog(window: Duration) -> Result<StepPolicy, crate::PolicyError> {
    StepPolicy::new(test_version(), 1, Duration::from_secs(1), 1, window)
}

async fn completes_after_terminal(
    tool: &str,
    delay: Duration,
    window: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut source = ScriptSource::new(vec![vec![call(tool)?, stop()]]);
    let mut history = FakeHistory::new();
    let completed = Arc::new(AtomicUsize::new(0));
    let (_interrupt, cancellation) = step_interrupt();
    let started = tokio::time::Instant::now();
    let (owner, report) = StepDriver::run(
        step(),
        watchdog(window)?,
        &mut source,
        &mut history,
        Arc::new(YieldingTools {
            delay,
            completed: Arc::clone(&completed),
        }),
        RecordingOwner::new(),
        cancellation,
    )
    .await;
    assert_eq!(
        report.result,
        StepResult::Ended {
            finish: FinishReason::Stop
        }
    );
    assert_eq!(started.elapsed(), delay);
    assert_eq!(completed.load(Ordering::SeqCst), 1);
    assert_eq!(source.opens.load(Ordering::SeqCst), 1);
    assert_eq!(owner.attempt_terminal_count(), 1);
    assert_eq!(owner.step_terminal_count(), 1);
    assert!(matches!(
        owner.tool_terminals().as_slice(),
        [(_, ToolOutcome::Completed { .. })]
    ));
    let provider = owner.committed.iter().position(|fact| matches!(fact,
        DurableFact::Fragment { fragment } if matches!(fragment.as_ref(), AttemptFragment::ProviderTerminal { .. })
    )).ok_or("provider terminal absent")?;
    let terminal = owner
        .committed
        .iter()
        .position(|fact| matches!(fact, DurableFact::ToolTerminal { .. }))
        .ok_or("tool terminal absent")?;
    assert!(provider < terminal);
    assert!(
        terminal
            < owner
                .attempt_terminal_index()
                .ok_or("attempt terminal absent")?
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn rel14_write_stdin_can_poll_for_five_minutes_after_the_provider_terminal(
) -> Result<(), Box<dyn std::error::Error>> {
    completes_after_terminal(
        "write_stdin",
        Duration::from_secs(300),
        Duration::from_secs(60),
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn rel14_exec_command_yield_outlives_a_shorter_provider_watchdog(
) -> Result<(), Box<dyn std::error::Error>> {
    completes_after_terminal(
        "exec_command",
        Duration::from_secs(30),
        Duration::from_secs(1),
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn rel14_a_running_tool_does_not_hide_an_unfinished_provider_stall(
) -> Result<(), Box<dyn std::error::Error>> {
    let window = Duration::from_secs(60);
    let mut source = ScriptSource::stalling(vec![vec![call("write_stdin")?]]);
    let mut history = FakeHistory::new();
    let completed = Arc::new(AtomicUsize::new(0));
    let (_interrupt, cancellation) = step_interrupt();
    let started = tokio::time::Instant::now();
    let (owner, report) = StepDriver::run(
        step(),
        watchdog(window)?,
        &mut source,
        &mut history,
        Arc::new(YieldingTools {
            delay: window * 5,
            completed: Arc::clone(&completed),
        }),
        RecordingOwner::new(),
        cancellation,
    )
    .await;
    assert_eq!(started.elapsed(), window);
    assert_eq!(completed.load(Ordering::SeqCst), 0);
    assert_eq!(report.receipts.len(), 1);
    assert!(matches!(&report.receipts[0].outcome,
        StepOutcome::Failed { failure } if failure.reason() == &AttemptTerminalReason::ProviderFailure { class: TerminalClass::NoProgressTimeout }
    ));
    assert!(matches!(
        owner.tool_terminals().as_slice(),
        [(
            _,
            ToolOutcome::Cancelled {
                by: InterruptionSource::ManagedShutdown
            }
        )]
    ));
    assert_eq!(owner.step_terminal_count(), 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn rel14_a_completed_provider_does_not_disable_user_interruption_of_a_tool(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut source = ScriptSource::new(vec![vec![call("write_stdin")?, stop()]]);
    let mut history = FakeHistory::new();
    let completed = Arc::new(AtomicUsize::new(0));
    let (interrupt, cancellation) = step_interrupt();
    let started = tokio::time::Instant::now();
    let driver = StepDriver::run(
        step(),
        watchdog(Duration::from_secs(60))?,
        &mut source,
        &mut history,
        Arc::new(YieldingTools {
            delay: Duration::from_secs(300),
            completed: Arc::clone(&completed),
        }),
        RecordingOwner::new(),
        cancellation,
    );
    let user = async {
        tokio::time::sleep(Duration::from_secs(120)).await;
        interrupt.interrupt();
    };
    let ((owner, report), ()) = tokio::join!(driver, user);
    assert_eq!(started.elapsed(), Duration::from_secs(120));
    assert!(matches!(report.result, StepResult::Failed { failure }
        if failure.reason() == &StepTerminalReason::Interrupted { by: InterruptionSource::User }));
    assert_eq!(completed.load(Ordering::SeqCst), 0);
    assert!(matches!(
        owner.tool_terminals().as_slice(),
        [(
            _,
            ToolOutcome::Cancelled {
                by: InterruptionSource::User
            }
        )]
    ));
    assert_eq!(owner.step_terminal_count(), 1);
    Ok(())
}

pub(super) struct HeartbeatReader {
    observer: Option<grapt_provider::ProviderActivityObserver>,
    /// What arrives, and how many pings precede each. Then pings alone.
    fragments: std::vec::IntoIter<(usize, AttemptFragment)>,
    /// How long the account's cooldown holds the request back.
    cooldown: Option<Duration>,
    working: bool,
}

impl crate::ProviderReader for HeartbeatReader {
    fn observe_activity(&mut self, observer: grapt_provider::ProviderActivityObserver) {
        self.observer = Some(observer);
    }

    async fn next(&mut self) -> Option<AttemptFragment> {
        let Some(observer) = &self.observer else {
            panic!("attempt did not observe provider activity");
        };
        if let Some(cooldown) = self.cooldown.take() {
            observer(grapt_provider::ProviderActivity::WaitingForCooldown);
            tokio::time::sleep(cooldown).await;
            observer(grapt_provider::ProviderActivity::CooldownFinished);
        }
        let (pings, fragment) = self.fragments.next().unzip();
        let activity = if self.working {
            grapt_provider::ProviderActivity::Working
        } else {
            grapt_provider::ProviderActivity::Heartbeat
        };
        for _ in 0..pings.unwrap_or(usize::MAX) {
            tokio::time::sleep(Duration::from_secs(10)).await;
            observer(activity);
        }
        fragment
    }
}

#[derive(Default)]
pub(super) struct HeartbeatSource {
    pub(super) fragments: Vec<(usize, AttemptFragment)>,
    cooldown: Option<Duration>,
    working: bool,
}

impl AttemptSource for HeartbeatSource {
    type Reader = HeartbeatReader;

    fn prepare(
        &mut self,
        _step: StepNumber,
        _ordinal: u32,
        _generation: HistoryGeneration,
    ) -> AttemptPreparation<Self::Reader> {
        let fragments = self.fragments.clone().into_iter();
        let (cooldown, working) = (self.cooldown, self.working);
        admitted(UnopenedAttempt::new(attempt("att_heartbeat"), move || {
            HeartbeatReader {
                observer: None,
                fragments,
                cooldown,
                working,
            }
        }))
    }
}

/// One Step under the ruled policy, and the minutes it took.
async fn run_ruled(
    mut source: HeartbeatSource,
) -> Result<(u64, RecordingOwner, crate::step::StepReport), crate::PolicyError> {
    let (_interrupt, cancellation) = step_interrupt();
    let started = tokio::time::Instant::now();
    let (owner, report) = StepDriver::run(
        step(),
        StepPolicy::ruled_default()?,
        &mut source,
        &mut FakeHistory::new(),
        Arc::new(InstantTools),
        RecordingOwner::new(),
        cancellation,
    )
    .await;
    Ok((started.elapsed().as_secs() / 60, owner, report))
}

/// The one attempt timed out, for the reason its detail names.
fn assert_timed_out(report: &crate::step::StepReport, detail: &str) {
    assert!(
        matches!(report.receipts.as_slice(), [receipt] if matches!(
            &receipt.outcome, StepOutcome::Failed { failure }
                if failure.reason() == &AttemptTerminalReason::ProviderFailure { class: TerminalClass::NoProgressTimeout }
                    && failure.detail().as_str().contains(detail)
        )),
        "{report:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn heartbeat_only_stream_reaches_the_no_output_bound_and_is_not_retried(
) -> Result<(), crate::PolicyError> {
    let (minutes, owner, report) = run_ruled(HeartbeatSource::default()).await?;
    assert_eq!(minutes, 15);
    assert!(owner
        .observations
        .contains(&crate::owner::Observation::ProviderHeartbeat));
    assert_timed_out(&report, "no model output");
    Ok(())
}

/// Output every ten minutes restarts the no-output bound, never the hour. An
/// opened block is no output.
#[tokio::test(start_paused = true)]
async fn output_restarts_the_no_output_bound_but_not_the_attempt_bound(
) -> Result<(), crate::PolicyError> {
    let block = text("more");
    let mut fragments = vec![(0, block[0].clone())];
    fragments.extend(vec![(59, block[1].clone()); 3]);
    for (ending, minutes) in [(Some((59, stop())), 39), (None, 60)] {
        let mut source = HeartbeatSource::default();
        source.fragments.clone_from(&fragments);
        let ends = ending.is_some();
        match ending {
            Some(ending) => source.fragments.push(ending),
            None => source.fragments.extend(vec![(59, block[1].clone()); 9]),
        }
        let (took, _, report) = run_ruled(source).await?;
        assert_eq!(took, minutes, "{report:?}");
        if ends {
            assert!(matches!(report.result, StepResult::Ended { .. }));
        } else {
            assert_timed_out(&report, "overall time limit");
        }
    }
    Ok(())
}

/// A piece of reasoning the provider hides is an empty delta, and output. An
/// empty text delta is none.
#[tokio::test(start_paused = true)]
async fn hidden_reasoning_ends_only_at_the_attempt_bound() -> Result<(), crate::PolicyError> {
    let (block, state) = (grapt_provider::BlockOrdinal::new(0), AdapterState::none());
    let hidden = AttemptFragment::ReasoningDelta {
        block,
        text: String::new(),
        state: state.clone(),
    };
    let opened = AttemptFragment::ReasoningOpened { block, state };
    let blank = text("");
    for (opened, delta, minutes, detail) in [
        (opened, hidden, 60, "overall time limit"),
        (blank[0].clone(), blank[1].clone(), 15, "no model output"),
    ] {
        let mut source = HeartbeatSource::default();
        source.fragments.push((0, opened));
        source.fragments.extend(vec![(59, delta); 9]);
        let (took, _, report) = run_ruled(source).await?;
        assert_eq!(took, minutes, "{report:?}");
        assert_timed_out(&report, detail);
    }
    Ok(())
}

/// The request was not sent yet, so its bound starts after the cooldown.
#[tokio::test(start_paused = true)]
async fn a_cooldown_is_not_time_without_output() -> Result<(), crate::PolicyError> {
    let source = HeartbeatSource {
        fragments: vec![(60, stop())],
        cooldown: Some(Duration::from_secs(20 * 60)),
        ..Default::default()
    };
    let (minutes, _, report) = run_ruled(source).await?;
    assert_eq!(minutes, 30);
    assert!(matches!(report.result, StepResult::Ended { .. }));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn working_activity_outlasts_no_output_and_ends_at_the_attempt_bound(
) -> Result<(), crate::PolicyError> {
    let source = HeartbeatSource {
        working: true,
        ..Default::default()
    };
    let (minutes, _, report) = run_ruled(source).await?;
    assert_eq!(minutes, 60);
    assert_timed_out(&report, "overall time limit");
    Ok(())
}
