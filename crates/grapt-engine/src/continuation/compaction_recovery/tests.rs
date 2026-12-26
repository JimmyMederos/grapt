use super::*;

fn fixture(label: &str) -> Result<Session, String> {
    let session: SessionId = format!("ses_{}", label.replace('-', "_"))
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let input: MessageId = format!("msg_{}", label.replace('-', "_"))
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    Ok(Session::new(Registry::default(), session, input))
}

#[test]
fn cr_recovery_classifies_typed_causes_without_error_text() {
    let detail = |class, classification| ProviderFailureDetail {
        class,
        classification,
    };
    assert_eq!(
        Cause::of(Some(&detail(ProviderFailureClass::Authentication, None))),
        Cause::Authentication
    );
    assert_eq!(
        Cause::of(Some(&detail(ProviderFailureClass::QuotaExceeded, None))),
        Cause::Quota
    );
    assert_eq!(
        Cause::of(Some(&detail(ProviderFailureClass::Transport, None))),
        Cause::Transient
    );
    assert_eq!(
        Cause::of(Some(&detail(
            ProviderFailureClass::InvalidRequest,
            Some(FailureClassification::ContextOverflow)
        ))),
        Cause::Context
    );
    // A 400 that names no overflow refuses one request shape; the cold summary
    // and the next input are real retries, so it must not pause as `Other`.
    assert_eq!(
        Cause::of(Some(&detail(ProviderFailureClass::InvalidRequest, None))),
        Cause::Transient
    );
    // Classes that name nothing retryable stay a permanent pause.
    assert_eq!(
        Cause::of(Some(&detail(ProviderFailureClass::ContentPolicy, None))),
        Cause::Other
    );
}

/// Every attempt terminal reason maps to a cause, including the one that must
/// not read as a permanent pause: a watchdog stall carries its class only in
/// the reason, and an interrupt says nothing against the compaction.
#[test]
fn cr_every_terminal_reason_maps_to_its_cause() {
    use grapt_types::{AttemptTerminalReason, ProviderFailureClass as Terminal};
    let cases = [
        (
            AttemptTerminalReason::ProviderFailure {
                class: Terminal::NoProgressTimeout,
            },
            Cause::Transient,
            "a stall retries on the next input",
        ),
        (
            AttemptTerminalReason::ProviderFailure {
                class: Terminal::Transport,
            },
            Cause::Transient,
            "transport is retry-eligible",
        ),
        (
            AttemptTerminalReason::ProviderFailure {
                class: Terminal::Authentication,
            },
            Cause::Authentication,
            "credentials wait for a change",
        ),
        (
            AttemptTerminalReason::ProviderFailure {
                class: Terminal::Quota,
            },
            Cause::Quota,
            "credit waits for a successful response",
        ),
        (
            AttemptTerminalReason::ProviderFailure {
                class: Terminal::InvalidRequest,
            },
            Cause::Transient,
            "a refused request shape retries on the next input",
        ),
        (
            AttemptTerminalReason::ContextFailure {
                failure: grapt_types::ContextFailure::Overflow,
            },
            Cause::Context,
            "overflow waits for budget or rewind",
        ),
        (
            AttemptTerminalReason::Interrupted {
                by: grapt_types::InterruptionSource::User,
            },
            Cause::Transient,
            "an interrupt says nothing against the compaction",
        ),
        (
            AttemptTerminalReason::ProviderEnded {
                completion: grapt_types::ProviderCompletionDisposition::AssertedComplete,
            },
            Cause::Other,
            "an ended attempt is not a retryable failure",
        ),
        (
            AttemptTerminalReason::DurabilityFailure,
            Cause::Other,
            "a refused write is not retried by compaction",
        ),
    ];
    for (reason, expected, why) in cases {
        assert_eq!(Cause::of_reason(&reason), expected, "{reason:?}: {why}");
    }
}

/// SC-REL-13: a summary the full adapter kept waiting past its bound is a
/// transient failure, not a permanent one; any other
/// refusal keeps whatever cause the call itself recorded.
#[test]
fn a_saturated_summary_refusal_is_transient() {
    assert_eq!(
        Cause::of_refusal(&grapt_runtime::SummaryRefusal::saturated(
            "the adapter already holds its capacity of 1 active attempts"
        )),
        Some(Cause::Transient)
    );
    assert_eq!(
        Cause::of_refusal(&"summary call is repeated or names stale history".into()),
        None
    );
}

#[test]
fn a_summary_that_left_no_usable_context_trims_only_the_next_input() -> Result<(), String> {
    for (cause, trims) in [
        (Cause::NoProgress, true),
        (Cause::DidNotFit, true),
        (Cause::Unfittable, true),
        (Cause::Context, false),
    ] {
        let mut recovery = fixture("trim-next-input")?;
        recovery.failed(cause);
        assert!(!recovery.trim_requested(), "the same input is not trimmed");
        recovery.promote_input(
            &"msg_next_input"
                .parse()
                .map_err(|error: grapt_types::IdError| error.to_string())?,
        );
        assert_eq!(recovery.trim_requested(), trims, "{cause:?}");
        recovery.succeeded();
        assert!(!recovery.trim_requested());
    }
    Ok(())
}

#[test]
fn cr_recovery_public_failure_requires_a_report_and_is_consumed() -> Result<(), String> {
    let recovery = fixture("report-ownership")?;
    recovery.failed(Cause::Quota);
    // A failure nobody reported does not relabel the execution.
    assert_eq!(recovery.registry.take_failure(&recovery.session), None);
    recovery.report_failure();
    assert_eq!(
        recovery.registry.take_failure(&recovery.session),
        Some(Cause::Quota)
    );
    assert_eq!(recovery.registry.take_failure(&recovery.session), None);
    recovery.report_failure();
    // A later manual attempt replaces the observation without reporting an
    // automatic stop; stale advice cannot relabel its execution.
    recovery.failed(Cause::Authentication);
    assert_eq!(recovery.registry.take_failure(&recovery.session), None);
    Ok(())
}

/// A did-not-fit the runtime decided after a compaction that succeeded is
/// named so, and the next input runs trimmed.
#[test]
fn a_runtime_did_not_fit_names_itself_and_trims_the_next_input() -> Result<(), String> {
    let mut recovery = fixture("runtime-did-not-fit")?;
    assert_eq!(
        recovery.registry.did_not_fit(&recovery.session),
        Cause::DidNotFit
    );
    recovery.promote_input(
        &"msg_after_runtime_fit"
            .parse()
            .map_err(|error: grapt_types::IdError| error.to_string())?,
    );
    assert!(recovery.trim_requested());
    Ok(())
}

#[test]
fn provider_fallback_keeps_transport_malformed_and_timeout_distinct() {
    use grapt_types::{AttemptTerminalReason, ProviderFailureClass};
    for (class, expected) in [
        (ProviderFailureClass::Transport, "interrupted"),
        (
            ProviderFailureClass::NoProgressTimeout,
            "no-progress-timeout",
        ),
        (ProviderFailureClass::InvalidProviderOutput, "malformed"),
        (ProviderFailureClass::InvalidRequest, "refused"),
    ] {
        assert_eq!(
            fallback_reason(&AttemptTerminalReason::ProviderFailure { class }),
            expected
        );
    }
}

/// A body limit binds only the target that refused: another route or model
/// starts unbounded, and a larger request that succeeds on the refusing target
/// clears the observation instead of holding later requests under it.
#[test]
fn a_body_limit_belongs_to_its_target_and_a_larger_success_clears_it() -> Result<(), String> {
    let recovery = fixture("body-limit-target")?;
    let gateway = BodyTarget::new("rt_gateway", "openai", "gpt-test");
    let direct = BodyTarget::new("rt_direct", "openai", "gpt-test");
    let other_model = BodyTarget::new("rt_gateway", "openai", "gpt-other");
    recovery.body_refused(&gateway, 42_000);
    recovery.body_refused(&gateway, 40_000);
    recovery.body_refused(&gateway, 41_000);
    assert_eq!(recovery.body_limit(&gateway), Some(40_000));
    assert_eq!(recovery.body_limit(&direct), None);
    assert_eq!(recovery.body_limit(&other_model), None);
    // A smaller success says nothing about the limit; one at or above it does.
    recovery.body_accepted(&gateway, 39_999);
    assert_eq!(recovery.body_limit(&gateway), Some(40_000));
    recovery.body_accepted(&direct, 90_000);
    assert_eq!(recovery.body_limit(&gateway), Some(40_000));
    recovery.body_accepted(&gateway, 40_000);
    assert_eq!(recovery.body_limit(&gateway), None);
    Ok(())
}

/// The trim target climbs from what a target answered, and what a Session
/// learned survives a restart through its durable record, which an
/// unchanged bound does not rewrite.
#[test]
fn learned_body_bounds_bisect_and_survive_a_restart() -> Result<(), String> {
    let recovery = fixture("body-limit-restart")?;
    let gateway = BodyTarget::new("rt_gateway", "openai", "gpt-test");
    let session = recovery.session.clone();
    recovery
        .registry
        .restore_body_limits(&session, || Ok::<_, String>(Vec::new()))?;
    recovery.body_refused(&gateway, 40_000);
    assert_eq!(recovery.body_target(&gateway), Some(1));
    recovery.body_accepted(&gateway, 10_000);
    assert_eq!(recovery.body_target(&gateway), Some(25_000));
    let mut written = Vec::new();
    recovery.registry.persist_body_limits(&session, |limits| {
        written = limits.to_vec();
        Ok::<_, String>(())
    })?;
    assert_eq!(written.len(), 1);
    let restarted = Session::new(Registry::default(), session.clone(), recovery.input.clone());
    restarted
        .registry
        .restore_body_limits(&session, || Ok::<_, String>(written.clone()))?;
    assert_eq!(restarted.body_limit(&gateway), Some(40_000));
    assert_eq!(restarted.body_target(&gateway), Some(25_000));
    restarted
        .registry
        .persist_body_limits(&session, |_| Err("rewrote".to_owned()))?;
    restarted.body_accepted(&gateway, 40_000);
    let mut cleared = None;
    restarted.registry.persist_body_limits(&session, |limits| {
        cleared = Some(limits.len());
        Ok::<_, String>(())
    })?;
    assert_eq!(cleared, Some(0));
    Ok(())
}

/// A Session forgotten at capacity is forgotten whole: once its entry is
/// gone, or before its log was ever read, nothing is written over that log,
/// so saturation never records an emptier state than the log holds. A
/// second unexplained overflow on one target, with no answer between,
/// bounds it provisionally at the smaller body; an answer refines that.
#[test]
fn saturation_never_overwrites_a_log_and_repeated_overflows_bound_a_target() -> Result<(), String> {
    let recovery = fixture("body-limit-saturated")?;
    let gateway = BodyTarget::new("rt_gateway", "openai", "gpt-test");
    let session = recovery.session.clone();
    let limit = grapt_session::notice::BodyLimit {
        target: grapt_session::notice::CalibrationTarget::new(gateway.0.clone()).ok_or("target")?,
        refused: 40_000,
        accepted: None,
        settled: false,
    };
    let unwritten = |at: &SessionId| {
        recovery
            .registry
            .persist_body_limits(at, |_| Err("overwrote the log".to_owned()))
    };
    recovery.body_refused(&gateway, 30_000);
    unwritten(&session)?;
    let registry = &recovery.registry;
    registry.restore_body_limits(&session, || Ok::<_, String>(vec![limit.clone()]))?;
    assert_eq!(recovery.body_limit(&gateway), Some(30_000));
    for other in 0..MAX_SESSIONS {
        let other: SessionId = format!("ses_other_{other}")
            .parse()
            .map_err(|e| format!("{e}"))?;
        registry.restore_body_limits(&other, || Ok::<_, String>(vec![limit.clone()]))?;
    }
    assert_eq!(recovery.body_limit(&gateway), None);
    unwritten(&session)?;
    recovery.overflow_unexplained(&gateway, 90_000);
    assert_eq!(recovery.body_limit(&gateway), None);
    recovery.body_accepted(&gateway, 1);
    recovery.overflow_unexplained(&gateway, 80_000);
    assert_eq!(recovery.body_limit(&gateway), None);
    recovery.overflow_unexplained(&gateway, 70_000);
    assert_eq!(recovery.body_limit(&gateway), Some(70_000));
    recovery.body_accepted(&gateway, 20_000);
    assert_eq!(recovery.body_target(&gateway), Some(45_000));
    unwritten(&session)
}

#[test]
fn prior_accepted_body_seeds_the_first_refusal_target_instead_of_dropping_to_a_floor(
) -> Result<(), String> {
    let registry = Registry::default();
    let session: SessionId = "ses_prior_accepted".parse().map_err(|e| format!("{e}"))?;
    let input: MessageId = "msg_prior_accepted".parse().map_err(|e| format!("{e}"))?;
    let recovery = Session::new(registry, session, input);
    let gateway = BodyTarget::new("https://gw.example", "openai", "review");

    recovery.body_accepted(&gateway, 32_735);
    assert_eq!(recovery.body_limit(&gateway), None);
    assert_eq!(recovery.body_target(&gateway), None);

    // First refusal just above the previously accepted size aims at that
    // known-good size rather than collapsing to 1 byte.
    recovery.body_refused(&gateway, 32_882);
    assert_eq!(recovery.body_limit(&gateway), Some(32_882));
    assert_eq!(recovery.body_target(&gateway), Some(32_736));

    // A later refusal below the remembered accepted size discards it.
    let smaller_target = BodyTarget::new("https://gw2.example", "openai", "review");
    recovery.body_accepted(&smaller_target, 40_000);
    recovery.body_refused(&smaller_target, 30_000);
    assert_eq!(recovery.body_target(&smaller_target), Some(1));
    Ok(())
}
