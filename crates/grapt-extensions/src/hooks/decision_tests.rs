//! Hook output decisions: structured refusals dominate and never degrade into
//! skippable failures.
use super::{parse, HookError};

#[test]
fn structured_denials_dominate_allow_and_duplicate_decisions_fail_closed() {
    for output in [
        r#"{"decision":"allow","hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"deny wins"}}"#,
        r#"{"decision":"block","reason":"deny wins","hookSpecificOutput":{"permissionDecision":"allow"}}"#,
        r#"{"continue":false,"stopReason":"deny wins","decision":"allow"}"#,
        r#"{"decision":"allow","decision":"block","reason":"deny wins"}"#,
        r#"{"hookSpecificOutput":{"permissionDecision":123}}"#,
    ] {
        assert!(
            parse(output, false).is_err(),
            "structured refusal allowed: {output}"
        );
    }
}

/// An explicit refusal stays a refusal, never a skippable hook failure: not as
/// a legacy deny, nor beside an extra field.
#[test]
fn explicit_refusals_are_never_skippable_failures() {
    for (output, controls) in [
        (r#"{"decision":"deny","reason":"no"}"#, false),
        // A malformed reason never weakens the refusal it explains.
        (r#"{"decision":"block","reason":123}"#, false),
        (r#"{"decision":"block","reason":123}"#, true),
        (r#"{"continue":false,"stopReason":{"why":1}}"#, false),
        (r#"{"continue":false,"stopReason":{"why":1}}"#, true),
        (
            r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":7}}"#,
            false,
        ),
        (
            r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":5}}}"#,
            true,
        ),
        (r#"{"decision":"block","extra":1}"#, true),
        (
            r#"{"hookSpecificOutput":{"permissionDecision":"deny","extra":1}}"#,
            true,
        ),
        (
            r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","extra":1}}}"#,
            true,
        ),
    ] {
        assert!(
            matches!(parse(output, controls), Err(HookError::Refused(_))),
            "{output}"
        );
    }
}
