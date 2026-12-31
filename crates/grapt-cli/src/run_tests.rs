#[test]
fn auto_refuses_removal_and_skip_approves_classified_ordinary_requests() {
    use crate::AutoReply;
    let policy = serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":false}});
    for action in ["fs.modify", "fs.create", "fs.overwrite", "shell", "mcp_x"] {
        assert_eq!(
            super::auto_reply_for(action, AutoReply::Auto, Some(&policy)),
            "once",
            "{action}"
        );
    }
    for action in ["fs.delete", "fs.move"] {
        assert_eq!(
            super::auto_reply_for(action, AutoReply::Auto, Some(&policy)),
            "reject",
            "{action}"
        );
        assert_eq!(
            super::auto_reply_for(action, AutoReply::Everything, Some(&policy)),
            "once",
            "{action}"
        );
    }
}

#[test]
fn auto_uses_the_authoritative_patch_and_owner_classification() {
    use crate::AutoReply;
    for action in ["fs.modify", "patch", "edit"] {
        let protected = serde_json::json!({"policy":{"ownerFloor":true,"removesFiles":false}});
        for mode in [AutoReply::Auto, AutoReply::Everything] {
            assert_eq!(
                super::auto_reply_for(action, mode, Some(&protected)),
                "reject"
            );
        }
    }
    let removal = serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":true}});
    assert_eq!(
        super::auto_reply_for("patch", AutoReply::Auto, Some(&removal)),
        "reject"
    );
    assert_eq!(
        super::auto_reply_for("patch", AutoReply::Everything, Some(&removal)),
        "once"
    );
    let ordinary = serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":false}});
    assert_eq!(
        super::auto_reply_for("patch", AutoReply::Auto, Some(&ordinary)),
        "once"
    );
    for action in ["patch", "fs.modify", "shell"] {
        for mode in [AutoReply::Auto, AutoReply::Everything] {
            assert_eq!(super::auto_reply_for(action, mode, None), "reject");
            assert_eq!(
                super::auto_reply_for(
                    action,
                    mode,
                    Some(&serde_json::json!({"policy":{"ownerFloor":false}}))
                ),
                "reject"
            );
        }
    }
    for action in ["sandbox.msys_unconfined", "sandbox.write"] {
        for mode in [AutoReply::Auto, AutoReply::Everything] {
            assert_eq!(
                super::auto_reply_for(action, mode, Some(&ordinary)),
                "reject",
                "auto-approval mode {mode:?} must not auto-approve containment action {action}"
            );
        }
        assert!(
            super::auto_reject_reason(action, Some(&ordinary))
                .contains("sandbox containment requires explicit interactive consent"),
            "unexpected refusal reason for {action}"
        );
    }
    for bad in [
        serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":false,"afterRejection":true}}),
        serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":false,"afterRejection":"true"}}),
        serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":false,"laterFlag":true}}),
        serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":"false"}}),
    ] {
        for mode in [AutoReply::Auto, AutoReply::Everything] {
            assert_eq!(
                super::auto_reply_for("fs.modify", mode, Some(&bad)),
                "reject"
            );
        }
    }
    let after_reject = serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":false,"afterRejection":true}});
    assert!(super::auto_reject_reason("shell", Some(&after_reject))
        .contains("earlier permission request in this turn was rejected"));
}

#[test]
fn a_refusal_names_the_request_safely_and_what_to_do_next() {
    use crate::AutoReply;
    let policy = |removes: bool| serde_json::json!({"policy":{"ownerFloor":false,"removesFiles":removes,"afterRejection":!removes}});
    let (removal, after_reject) = (policy(true), policy(false));
    let command = format!("cat <<'EOF'\n{}\nEOF", "x\u{e9} ".repeat(400));
    let request = super::refused_request("shell", &[&command]);
    assert!(request.starts_with("shell (cat <<'EOF' x") && request.ends_with("\u{2026})"));
    assert!(request.chars().count() <= super::MAX_REFUSED_RESOURCE_CHARS + "shell ()".len());
    assert_eq!(
        super::refused_request("shell", &["a\u{1b}]0;x\u{7}b\u{9b}2J\r\n c"]),
        "shell (a ]0;x b 2J c)"
    );
    for (mode, option) in [
        (AutoReply::Auto, "(--auto)"),
        (AutoReply::Everything, "(--dangerously-skip-permissions)"),
    ] {
        for metadata in [&removal, &after_reject] {
            let told = super::auto_refusal(&request, "shell", mode, Some(metadata));
            for part in [&request, option, "No user is present", "stay blocked"] {
                assert!(told.contains(part), "{told}");
            }
        }
    }
}

use super::{ProgressBound, RunError, MAX_SSE_RECONNECTS, MAX_TERMINAL_POLLS};

#[test]
fn reconnects_count_only_without_durable_progress_between_them() {
    let mut bound = ProgressBound::default();
    for _routine_end in 0..1_000 {
        bound.observe(true);
        assert!(
            bound.reconnect().is_ok(),
            "CLT101 a progressing turn exhausted its reconnect bound"
        );
    }
    // The last reconnect above already counts as the first without progress.
    for _stalled in 1..MAX_SSE_RECONNECTS {
        assert!(bound.reconnect().is_ok());
    }
    assert!(matches!(
        bound.reconnect(),
        Err(RunError::SseReconnectBound { maximum }) if maximum == MAX_SSE_RECONNECTS
    ));
}

#[test]
fn quiet_polls_count_only_since_the_last_durable_progress() {
    let mut bound = ProgressBound::default();
    for _progressing_quiet_period in 0..10 {
        for _quiet in 1..MAX_TERMINAL_POLLS {
            assert!(
                !bound.quiet_poll_exhausted(),
                "CLT103 quiet polls accumulated across durable progress"
            );
        }
        bound.observe(true);
    }
    for _quiet in 1..MAX_TERMINAL_POLLS {
        assert!(!bound.quiet_poll_exhausted());
    }
    assert!(bound.quiet_poll_exhausted());
}

#[test]
fn an_unchanged_relist_is_not_progress() {
    let mut bound = ProgressBound::default();
    for _unchanged in 0..MAX_SSE_RECONNECTS {
        bound.observe(false);
        assert!(bound.reconnect().is_ok());
    }
    bound.observe(false);
    assert!(bound.reconnect().is_err());
}

#[test]
fn observed_sse_event_bound_survives_multi_strike_steps_and_stays_finite() {
    use super::{RunWatch, MAX_OBSERVED_SSE_EVENTS, MAX_TOTAL_OBSERVED_SSE_EVENTS};
    let mut watch = RunWatch::new(false, crate::CliLimits::production());
    // Three 32,768-token steps (> 65,536 total events) succeed when durable progress advances.
    for _step in 0..3 {
        for _delta in 0..33_000 {
            assert!(watch.count_event().is_ok());
        }
        watch.note_durable_progress();
    }
    // A non-progressing SSE flood still fails closed at MAX_OBSERVED_SSE_EVENTS.
    for _frame in 0..MAX_OBSERVED_SSE_EVENTS {
        assert!(watch.count_event().is_ok());
    }
    assert!(matches!(
        watch.count_event(),
        Err(RunError::SseEventBound { maximum }) if maximum == MAX_OBSERVED_SSE_EVENTS
    ));
    // And even with durable progress, total frames are still strictly finite.
    let mut capped = RunWatch::new(false, crate::CliLimits::production());
    capped.total_observed_events = MAX_TOTAL_OBSERVED_SSE_EVENTS;
    assert!(matches!(
        capped.count_event(),
        Err(RunError::SseEventBound { maximum }) if maximum == MAX_TOTAL_OBSERVED_SSE_EVENTS
    ));
}

#[test]
fn retry_context_requires_a_provider_failure_and_ends_on_progress(
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let mut bound = ProgressBound::default();
    let event = |status| {
        let frame = json!({"type":"session.status","id":"evt_1","created":1,"data":{"sessionID":"ses_a","status":status}});
        crate::AdvisoryEvent::decode_sse(
            format!("event: message\ndata: {frame}\n\n").as_bytes(),
            crate::CliLimits::production(),
        )
    };
    let retry = |reason, attempt, message| {
        json!({"type":"retry","next":123,"attempt":attempt,"message":message,
        "action":{"reason":reason,"provider":"test","title":"title","message":"message","label":"label"}})
    };
    for reason in ["provider_slot", "context_preparation", "local_capacity"] {
        bound.note_retry(&event(retry(reason, 1, "waiting"))?);
    }
    for status in [
        retry("transport", 0, "wait"),
        retry("transport", 1, ""),
        retry("transport", 1, " \n\t"),
        json!({"type":"retry","attempt":1,"message":"missing next"}),
    ] {
        bound.note_retry(&event(status)?);
    }
    assert!(bound.last_provider_retry.is_none());
    for (reason, phrase) in [
        ("transport", "not answering"),
        ("rate_limited", "rate-limited"),
        ("credential_refreshed", "credentials were refreshed"),
    ] {
        bound.note_retry(&event(retry(reason, 2, " sl\now "))?);
        bound.note_retry(&event(json!({"type":"busy"}))?);
        let wait = grapt_client::api::SessionActivity {
            parked: false,
            command_running: false,
            provider_waiting: true,
            woken_by: None,
        };
        assert!(bound.observe_activity(&wait, false));
        let detail = bound.last_provider_retry.as_deref().unwrap_or_default();
        assert!(
            detail.contains(phrase) && detail.contains("attempt 2 (slow)"),
            "{detail}"
        );
        bound.observe(true);
        assert!(bound.last_provider_retry.is_none());
    }
    Ok(())
}
