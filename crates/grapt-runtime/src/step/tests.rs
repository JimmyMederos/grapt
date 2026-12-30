use super::*;

/// A named version for tests that build their own policy. Tests must supply
/// a real identity too: `PolicyLimit` names the policy that fired, so a
/// test whose policy had no identity would prove nothing about that field.
fn test_version() -> PolicyVersion {
    match PolicyVersion::new("test-policy/1") {
        Some(version) => version,
        None => panic!("a non-empty literal must build a PolicyVersion"),
    }
}

/// This crate's own ruled default policy, unwrapped for tests.
fn ruled() -> StepPolicy {
    match StepPolicy::ruled_default() {
        Ok(policy) => policy,
        Err(error) => panic!("the crate's ruled default policy must be valid: {error}"),
    }
}

#[tokio::test(start_paused = true)]
async fn dropping_a_pending_provider_read_clears_its_wait() {
    use grapt_provider::ProviderActivity;
    let waits = ProviderWaits::default();
    let read = async {
        let _wait = waits.begin();
        assert!(waits.waiting());
        waits.observe(ProviderActivity::WaitingForCooldown);
        assert!(!waits.waiting());
        waits.observe(ProviderActivity::CooldownFinished);
        assert!(waits.waiting());
        std::future::pending::<()>().await;
    };
    assert!(tokio::time::timeout(Duration::from_secs(1), read)
        .await
        .is_err());
    assert!(!waits.waiting());
}

#[test]
fn opening_grows_only_up_to_stream_silence() -> Result<(), PolicyError> {
    let window = Duration::from_secs(60);
    let flat = StepPolicy::new(test_version(), 5, Duration::ZERO, 1, window)?;
    for (ordinal, seconds) in (0..=5).zip([60, 60, 120, 180, 180, 180]) {
        assert_eq!(
            ruled().opening_timeout_for_attempt(ordinal),
            Duration::from_secs(seconds)
        );
        assert_eq!(flat.opening_timeout_for_attempt(ordinal), window);
    }
    Ok(())
}

#[test]
fn backoff_doubles_from_the_base() {
    let policy = ruled();
    assert_eq!(policy.backoff_for(1), Duration::from_secs(2));
    assert_eq!(policy.backoff_for(2), Duration::from_secs(4));
    assert_eq!(policy.backoff_for(3), Duration::from_secs(8));
}

#[test]
fn a_larger_provider_retry_after_wins() {
    let policy = ruled();
    let long = ProviderFailureClass::RateLimit {
        retry_after: Some(Duration::from_secs(30)),
    };
    assert_eq!(policy.delay_for(1, &long), Duration::from_secs(30));
    let hostile = ProviderFailureClass::RateLimit {
        retry_after: Some(Duration::from_secs(120)),
    };
    assert_eq!(policy.delay_for(1, &hostile), RATE_LIMIT_MAX_RETRY_DELAY);
    let short = ProviderFailureClass::RateLimit {
        retry_after: Some(Duration::from_millis(1)),
    };
    assert_eq!(policy.delay_for(1, &short), Duration::from_secs(2));
}

#[test]
fn the_default_is_the_oracle_policy() {
    assert_eq!(ruled().max_attempts(), 5);
    assert_eq!(ruled().max_overflow_rebuilds(), 1);
}

#[cfg(feature = "loopback-testkit")]
#[test]
fn testkit_waits_only_shorten_and_refuse_what_they_cannot_read() {
    let with = |name: &'static str, value: &'static str| {
        ruled().with_shorter_waits(|asked| (asked == name).then(|| value.into()))
    };
    for name in [
        "GRAPT_TESTKIT_NO_OUTPUT_MS",
        "GRAPT_TESTKIT_ATTEMPT_MS",
        "GRAPT_TESTKIT_NO_PROGRESS_MS",
        "GRAPT_TESTKIT_STREAM_SILENCE_MS",
    ] {
        assert_eq!(with(name, "0"), Err(PolicyError::ZeroTimeout));
        assert_eq!(with(name, "99999999"), Ok(ruled()));
        let shorter = with(name, "4000");
        assert!(
            shorter.is_ok_and(|policy| policy.version() != ruled().version()
                && policy.stream_silence() >= policy.no_progress_timeout())
        );
    }
    for (silence, cap) in [("3000", 3000), ("500", 1000)] {
        let policy = ruled().with_shorter_waits(|name| match name {
            "GRAPT_TESTKIT_NO_PROGRESS_MS" => Some("1000".into()),
            "GRAPT_TESTKIT_STREAM_SILENCE_MS" => Some(silence.into()),
            _ => None,
        });
        assert!(
            policy.is_ok_and(|p| p.no_progress_timeout() == Duration::from_secs(1)
                && p.opening_timeout_for_attempt(5) == Duration::from_millis(cap))
        );
    }
    for name in ["GRAPT_RETRY_BASE_MS", "GRAPT_TESTKIT_ATTEMPT_MS"] {
        for value in ["", "4s", "-1"] {
            let refused = Err(PolicyError::MalformedWait { name });
            assert_eq!(with(name, value), refused);
        }
    }
}

#[test]
fn invalid_policies_are_rejected_at_construction() {
    let ok = Duration::from_secs(1);
    assert_eq!(
        StepPolicy::new(test_version(), 0, ok, 1, ok),
        Err(PolicyError::NoAttempts)
    );
    assert_eq!(
        StepPolicy::new(test_version(), 5, ok, 2, ok),
        Err(PolicyError::TooManyRebuilds { requested: 2 })
    );
    assert_eq!(
        StepPolicy::new(test_version(), 5, ok, 1, Duration::ZERO),
        Err(PolicyError::ZeroTimeout)
    );
    assert!(
        StepPolicy::new(
            test_version(),
            1,
            Duration::ZERO,
            0,
            Duration::from_millis(1)
        )
        .is_ok(),
        "short durations and zero backoff stay constructible for tests"
    );
}

#[test]
fn a_generation_advance_is_checked_not_saturating() {
    let first = HistoryGeneration::new(7);
    match first.next() {
        Some(next) => {
            assert_eq!(next.value(), 8);
            assert!(next > first);
        }
        None => panic!("7 must advance"),
    }
    // At the ceiling it refuses rather than standing still. A saturating
    // advance would let a rebuild look like it observed new history.
    assert_eq!(HistoryGeneration::new(u64::MAX).next(), None);
}

#[tokio::test]
async fn no_compaction_refuses_rather_than_pretending() {
    let mut history = NoCompaction;
    assert!(history.compact().await.is_err());
    assert!(history.reload().is_err());
}

#[test]
fn a_policy_over_the_ruled_cap_is_rejected() {
    let ok = Duration::from_secs(1);
    assert_eq!(
        StepPolicy::new(test_version(), MAX_TOTAL_ATTEMPTS + 1, ok, 1, ok),
        Err(PolicyError::TooManyAttempts {
            requested: MAX_TOTAL_ATTEMPTS + 1
        })
    );
    assert_eq!(
        StepPolicy::new(test_version(), u32::MAX, ok, 1, ok),
        Err(PolicyError::TooManyAttempts {
            requested: u32::MAX
        }),
        "an unbounded attempt count is the defect the cap exists to prevent"
    );
    assert!(StepPolicy::new(test_version(), MAX_TOTAL_ATTEMPTS, ok, 1, ok).is_ok());
}

#[test]
fn jittered_backoff_is_deterministic_bounded_and_varies_by_salt() {
    let step = StepNumber::new(3).unwrap_or_else(|| panic!("valid step"));
    let base = Duration::from_secs(10);
    let ceiling = Duration::from_secs(60);
    let salt_a = backoff::salt_from_str("pat_session_a_1");
    let salt_b = backoff::salt_from_str("pat_session_b_1");
    let first = backoff::jittered(base, step, 1, salt_a, ceiling);
    let second = backoff::jittered(base, step, 1, salt_a, ceiling);
    let other = backoff::jittered(base, step, 1, salt_b, ceiling);
    assert_eq!(first, second);
    assert_ne!(first, other);
    assert!(first >= base && first <= Duration::from_millis(12_500));
    assert_eq!(
        backoff::jittered(Duration::ZERO, step, 1, salt_a, ceiling),
        Duration::ZERO
    );
    assert_eq!(
        backoff::jittered(Duration::from_secs(60), step, 2, salt_a, ceiling),
        ceiling
    );
}

#[test]
fn stream_recovery_requires_a_settled_cut_and_another_step(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::supervisor::{AttemptReport, ProviderFailureDetail};
    let transport = TerminalClass::Transport;
    let mut report = AttemptReport {
        attempt: PhysicalAttemptId::new("att_settled_cut").ok_or("attempt")?,
        outcome: StepOutcome::Failed {
            failure: grapt_provider::AttemptFailure::new(
                grapt_types::AttemptTerminalReason::ProviderFailure { class: transport },
                "stream cut",
            ),
        },
        diagnostics: Diagnostics {
            visible_output: true,
            calls_settled: true,
            settled_local_calls: 1,
            ..Default::default()
        },
        provider_failure: Some(ProviderFailureDetail {
            class: ProviderFailureClass::Transport,
            classification: None,
        }),
        cancelled_by: None,
    };
    let decide =
        |report: &AttemptReport, policy: &StepPolicy| classify(report, policy, false, 1, 0, 0);
    let stop = AttemptDecision::Stop {
        reason: StepTerminalReason::ProviderFailure { class: transport },
    };
    let mut policy = ruled();
    assert_eq!(decide(&report, &policy), stop);
    policy.arm_stream_recovery(0);
    assert_eq!(decide(&report, &policy), AttemptDecision::ContinueAfterDrop);
    report.diagnostics.settled_local_calls = 0;
    assert_eq!(decide(&report, &policy), stop);
    report.diagnostics.settled_local_calls = 1;
    report.diagnostics.calls_settled = false;
    assert_eq!(decide(&report, &policy), stop);
    report.diagnostics.calls_settled = true;
    report.diagnostics.cancelled = true;
    assert_eq!(decide(&report, &policy), stop);
    report.diagnostics.cancelled = false;
    policy.arm_stream_recovery(policy.max_attempts() - 1);
    assert_eq!(decide(&report, &policy), stop);
    report.outcome = StepOutcome::OwnerRejected {
        error: OwnerError {
            reason: "refused".into(),
        },
    };
    policy.arm_stream_recovery(0);
    assert_eq!(decide(&report, &policy), AttemptDecision::Settled);
    Ok(())
}
