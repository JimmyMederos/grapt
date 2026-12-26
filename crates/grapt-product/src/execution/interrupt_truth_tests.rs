use grapt_types::SessionId;

fn session(value: &str) -> SessionId {
    match value.parse() {
        Ok(session) => session,
        Err(_) => panic!("test SessionId is valid"),
    }
}

/// An opt-in cap (`--max-steps` or an agent's `steps`) is the only Step
/// budget a coding chain can exhaust.
const CAP_POLICY: &str = "max-steps-v1";

fn sustained_failure() -> grapt_session::execution::Failure {
    grapt_session::execution::Failure::StepBudgetExhausted {
        policy: grapt_types::PolicyVersion::new(CAP_POLICY)
            .unwrap_or_else(|| panic!("Step budget policy refused")),
        spent: 8,
        granted: 8,
    }
}

#[test]
fn coding_chain_has_no_turn_budget() {
    assert!(
        super::coding_step_allowance().is_none(),
        "the coding chain gained a turn budget without an explicit product decision"
    );
}

#[test]
fn swr_b02_typed_wake_failures_keep_their_public_class() {
    use grapt_runtime::CoordinatorError;
    use grapt_session::execution::Failure;

    let session = session("ses_swr_public_failure");
    let budget = CoordinatorError::StepBudgetExhausted {
        session: session.clone(),
        policy: grapt_types::PolicyVersion::new(CAP_POLICY)
            .unwrap_or_else(|| panic!("Step budget policy refused")),
        spent: 8,
        granted: 8,
    };
    assert_eq!(
        super::observations::public_failure(&budget),
        sustained_failure()
    );
    let context = CoordinatorError::Context {
        session: session.clone(),
        failure: grapt_types::ContextFailure::CompactionNoProgress,
        continuity: None,
        trigger: None,
        reason: "step 3 failed: private runtime detail".to_owned(),
    };
    assert_eq!(
        super::observations::public_failure(&context),
        Failure::ContextLimit
    );
    let other = CoordinatorError::Run {
        session: session.as_str().to_owned(),
        reason: "provider said something private".to_owned(),
    };
    assert_eq!(
        super::observations::public_failure(&other),
        Failure::Generic
    );
    for failure in [sustained_failure(), Failure::ContextLimit, Failure::Generic] {
        let public = failure.public();
        assert!(!public.message.contains("private"), "{public:?}");
    }
    assert!(sustained_failure()
        .public()
        .message
        .contains("8 of 8 Steps"));
}

#[test]
fn native_continuity_failures_publish_closed_recovery_without_runtime_text() {
    use grapt_session::execution::ContinuityFailure;
    for cause in [
        ContinuityFailure::Capability,
        ContinuityFailure::Principal,
        ContinuityFailure::Incomplete,
        ContinuityFailure::Transport,
        ContinuityFailure::Rebound,
        ContinuityFailure::TimedOut { seconds: 7 },
    ] {
        let error = grapt_runtime::CoordinatorError::Context {
            session: session("ses_native_recovery"),
            failure: grapt_types::ContextFailure::ContinuityUnavailable,
            continuity: Some(cause),
            trigger: None,
            reason: "private-capability private-cursor hostile remote explanation".into(),
        };
        let public = super::observations::public_failure(&error).public();
        assert_eq!(public.name, "ContextLimit");
        assert_eq!(public.message, cause.message());
        assert!(!public.message.contains("private"));
        assert!(!public.message.contains("hostile"));
    }
    let unrelated = grapt_runtime::CoordinatorError::Context {
        session: session("ses_native_unrelated"),
        failure: grapt_types::ContextFailure::CompactionNoProgress,
        continuity: Some(ContinuityFailure::Capability),
        trigger: None,
        reason: "private runtime text".into(),
    };
    assert_eq!(
        super::observations::public_failure(&unrelated),
        grapt_session::execution::Failure::ContextLimit,
        "a diagnostic cannot relabel the actual context class"
    );
}

#[test]
fn structural_bound_did_not_fit_reports_payload_limit_not_token_window() {
    use grapt_session::execution::{CompactionRecovery, Failure};
    let error = grapt_runtime::CoordinatorError::Context {
        session: session("ses_payload_did_not_fit"),
        failure: grapt_types::ContextFailure::CompactionDidNotFit,
        continuity: None,
        trigger: Some(grapt_types::CompactionTrigger::StructuralBound),
        reason: "step 7 failed: context still exceeds structural request payload bound".into(),
    };
    let failure = super::observations::public_failure(&error);
    assert_eq!(
        failure,
        Failure::CompactionRecovery(CompactionRecovery::PayloadDidNotFit)
    );
    let public = failure.public();
    assert_eq!(public.name, "ContextLimit");
    assert!(
        public.message.contains("request structural limit")
            && public.message.contains("payload size")
            && public.message.contains("item/image count"),
        "{}",
        public.message
    );
    assert!(!public
        .message
        .contains("still did not fit the model's context window"));
    assert!(!public.message.contains("larger context window"));
    let status = grapt_session::service_state::State::failed(&failure);
    assert_eq!(
        status.action,
        Some(grapt_session::service_state::Action::FollowUp)
    );
}
