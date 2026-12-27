use super::{
    failure, policy, step, step_interrupt, stop, test_version, text, Arc, DurableFact, Duration,
    FakeHistory, InstantTools, InterruptionSource, Ordering, ProviderFailureClass, RecordingOwner,
    ScriptSource, StepDriver, StepPolicy, StepResult, StepTerminalReason, TerminalClass,
};

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_pre_cancelled_step_opens_zero_streams_and_mints_nothing() {
    let mut source = ScriptSource::new(vec![vec![stop()]]);
    let mut history = FakeHistory::new();
    let (interrupt, cancel) = step_interrupt();
    interrupt.interrupt();

    let (owner, report) = StepDriver::run(
        step(),
        policy(5),
        &mut source,
        &mut history,
        Arc::new(InstantTools),
        RecordingOwner::new(),
        cancel,
    )
    .await;

    assert_eq!(
        source.opens.load(Ordering::SeqCst),
        0,
        "a pre-cancelled Step must open no stream"
    );
    assert_eq!(
        source.mints.load(Ordering::SeqCst),
        0,
        "cancellation is checked before minting an identity"
    );
    assert!(report.receipts.is_empty(), "no attempt ran");
    match &report.result {
        StepResult::Failed { failure } => assert_eq!(
            failure.reason(),
            &StepTerminalReason::Interrupted {
                by: InterruptionSource::User
            }
        ),
        other => panic!("expected aborted, got {other:?}"),
    }
    assert_eq!(
        owner.step_terminal_count(),
        1,
        "the Step still records its one terminal"
    );
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_during_retry_backoff_completes_without_another_attempt() {
    // The backoff is 2s. Interrupting during it must abandon the wait rather
    // than sleeping it out and then opening another stream.
    let mut source = ScriptSource::new(vec![vec![failure(ProviderFailureClass::Transport)]]);
    let mut history = FakeHistory::new();
    let (interrupt, cancel) = step_interrupt();

    let driver = StepDriver::run(
        step(),
        policy(5),
        &mut source,
        &mut history,
        Arc::new(InstantTools),
        RecordingOwner::new(),
        cancel,
    );
    let interrupter = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        interrupt.interrupt();
    };
    let ((owner, report), ()) = tokio::join!(driver, interrupter);

    assert_eq!(
        report.receipts.len(),
        1,
        "the interrupt must not buy a second attempt"
    );
    assert_eq!(source.opens.load(Ordering::SeqCst), 1, "one stream only");
    match &report.result {
        StepResult::Failed { failure } => {
            assert_eq!(
                failure.reason(),
                &StepTerminalReason::Interrupted {
                    by: InterruptionSource::User
                }
            );
            assert!(failure.detail().as_str().contains("backoff"));
        }
        other => panic!("expected aborted during backoff, got {other:?}"),
    }
    assert_eq!(
        owner
            .committed
            .iter()
            .filter(|fact| matches!(fact, DurableFact::AttemptStarted { .. }))
            .count(),
        1,
        "no second AttemptStarted"
    );
}

// ---------------------------------------------------------------------------
// No-progress timeout: one window after the last commit
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_silent_stream_times_out_after_exactly_one_window() {
    // The window measures silence since the last COMMIT. AttemptStarted commits
    // immediately, so a silent stream must fail one window later — not two,
    // which is what sampling a counter before the start fact produced.
    let mut source = ScriptSource::stalling(vec![Vec::new()]);
    let mut history = FakeHistory::new();
    let (_interrupt, cancel) = step_interrupt();
    let window = Duration::from_secs(30);
    let policy = match StepPolicy::new(test_version(), 1, Duration::from_secs(2), 1, window) {
        Ok(policy) => policy,
        Err(error) => panic!("valid policy: {error}"),
    };

    let started = tokio::time::Instant::now();
    let (_owner, report) = StepDriver::run(
        step(),
        policy,
        &mut source,
        &mut history,
        Arc::new(InstantTools),
        RecordingOwner::new(),
        cancel,
    )
    .await;
    let elapsed = started.elapsed();

    match &report.result {
        StepResult::Failed { failure } => assert_eq!(
            failure.reason(),
            &StepTerminalReason::PolicyLimit {
                policy: test_version()
            },
            "a silent stream is a typed timeout"
        ),
        other => panic!("expected a timeout, got {other:?}"),
    }
    assert!(
        elapsed >= window,
        "must wait the full window before declaring a stall, waited {elapsed:?}"
    );
    assert!(
        elapsed < window * 2,
        "timed out after {elapsed:?}, which is more than a single {window:?} window"
    );
}

#[tokio::test(start_paused = true)]
async fn a_slow_opening_fits_the_second_window() {
    let mut source = ScriptSource::new(vec![vec![stop()]]);
    source.opening = Some(Duration::from_secs(45));
    let (_interrupt, cancel) = step_interrupt();
    let started = tokio::time::Instant::now();
    let (_, report) = StepDriver::run(
        step(),
        policy(2).with_stream_silence(Duration::from_secs(90)),
        &mut source,
        &mut FakeHistory::new(),
        Arc::new(InstantTools),
        RecordingOwner::new(),
        cancel,
    )
    .await;
    assert!(matches!(report.result, StepResult::Ended { .. }));
    assert_eq!(report.receipts.len(), 2);
    // 30s timeout, 2s plus jitter, then a 45s opening.
    assert!((77..78).contains(&started.elapsed().as_secs()));
}

#[tokio::test(start_paused = true)]
async fn a_mid_step_stall_times_out_one_window_after_the_last_commit() {
    // Progress happens, then silence. The deadline resets on that progress, so
    // the total stays inside two windows rather than accumulating a stale one.
    let mut source = ScriptSource::stalling(vec![text("started well")]);
    let mut history = FakeHistory::new();
    let (_interrupt, cancel) = step_interrupt();
    let window = Duration::from_secs(30);
    let policy = match StepPolicy::new(test_version(), 5, Duration::from_secs(2), 1, window) {
        Ok(policy) => policy,
        Err(error) => panic!("valid policy: {error}"),
    };

    let started = tokio::time::Instant::now();
    let (_owner, report) = StepDriver::run(
        step(),
        policy,
        &mut source,
        &mut history,
        Arc::new(InstantTools),
        RecordingOwner::new(),
        cancel,
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(report.receipts.len(), 1, "no retry after visible output");
    match &report.result {
        StepResult::Failed { failure } => {
            assert_eq!(
                failure.reason(),
                &StepTerminalReason::ProviderFailure {
                    class: TerminalClass::NoProgressTimeout
                }
            )
        }
        other => panic!("expected a timeout, got {other:?}"),
    }
    assert!(
        elapsed < window * 2,
        "a reset deadline must not allow nearly two windows of stall: {elapsed:?}"
    );
}

/// A provider that sends a large tool call whole goes quiet after its first
/// content. Before content, silence still ends at the shorter window.
#[tokio::test(start_paused = true)]
async fn silence_after_content_gets_the_longer_window() {
    let ruled = match StepPolicy::ruled_default() {
        Ok(policy) => policy,
        Err(error) => panic!("ruled policy: {error}"),
    };
    let mut called = text("I will write the file");
    match super::tool_watchdog::call("update_plan") {
        Ok(call) => called.push(call),
        Err(error) => panic!("tool call: {error}"),
    }
    let block = grapt_provider::BlockOrdinal::new(0);
    let unfinished = vec![grapt_provider::AttemptFragment::ReasoningOpened {
        block,
        state: grapt_provider::AdapterState::none(),
    }];
    for (script, window) in [
        (Vec::new(), ruled.no_progress_timeout()),
        (unfinished, ruled.stream_silence()),
        (called, ruled.stream_silence()),
    ] {
        let policy = match StepPolicy::new(
            test_version(),
            1,
            ruled.backoff_for(1),
            1,
            ruled.no_progress_timeout(),
        ) {
            Ok(policy) => policy.with_stream_silence(ruled.stream_silence()),
            Err(error) => panic!("valid policy: {error}"),
        };
        let mut source = ScriptSource::stalling(vec![script.clone()]);
        let mut history = FakeHistory::new();
        let (_interrupt, cancel) = step_interrupt();
        let started = tokio::time::Instant::now();
        let (_owner, _report) = StepDriver::run(
            step(),
            policy,
            &mut source,
            &mut history,
            Arc::new(InstantTools),
            RecordingOwner::new(),
            cancel,
        )
        .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= window && elapsed < window + Duration::from_secs(1),
            "{script:?}: stopped after {elapsed:?}, expected {window:?}"
        );
    }
}
