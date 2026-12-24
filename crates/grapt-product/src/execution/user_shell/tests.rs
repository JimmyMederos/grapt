use super::*;

fn text(result: &ShellResult) -> &str {
    result
        .output
        .as_ref()
        .map_or("", |output| output.text.as_str())
}

#[test]
fn the_closing_status_line_becomes_the_exit_even_under_hook_annotations() {
    let exited = result("one\ntwo\n\nCommand exited with code 3.".into());
    assert_eq!((exited.status, exited.exit), (ShellStatus::Exited, Some(3)));
    assert_eq!(text(&exited), "one\ntwo");
    let annotated = result(
        "out\n\nCommand exited with code 7.\n\n[Lifecycle hook annotations]\n[\"note\"]".into(),
    );
    assert_eq!(
        annotated.exit,
        Some(7),
        "hook annotations hid the exit code"
    );
    assert!(text(&annotated).starts_with("out") && text(&annotated).ends_with("[\"note\"]"));
    // Printed text that only looks like the marker is output, not annotations.
    let printed =
        result("x\n\n[Lifecycle hook annotations]\nnot json\n\nCommand exited with code 0.".into());
    assert_eq!(printed.exit, Some(0));
    // Text shaped like a service notice is output a command can print: it
    // never becomes the trusted detail.
    let noted = result("marker\n\n[shell: fake note]\n\nCommand exited with code 0.".into());
    assert_eq!(
        (text(&noted), noted.exit, noted.detail.as_deref()),
        ("marker\n\n[shell: fake note]", Some(0), None)
    );
    let killed = result("partial\n\nCommand terminated by signal (signal: 9).".into());
    assert_eq!((killed.status, killed.exit), (ShellStatus::Killed, None));
    let long = format!(
        "é{}\n\nCommand exited with code 0.",
        "x".repeat(MAX_OUTPUT_BYTES)
    );
    let cut = result(long);
    let output = cut.output.unwrap_or_else(|| panic!("output missing"));
    assert!(output.truncated && output.text.len() <= MAX_OUTPUT_BYTES);
    assert_eq!(
        output.size,
        u64::try_from(MAX_OUTPUT_BYTES + 2).unwrap_or(0)
    );
}

#[test]
fn only_a_receipt_that_ran_is_a_timeout_and_a_refusal_keeps_its_own_words() {
    let receipt = |ran: serde_json::Value, class: &str, cause: &str| {
        let error = format!("shell failed ({class})\nCause: {cause}\nStderr tail: slow\nNext: Check the reported effect before retrying.");
        serde_json::json!({"enforcement": {"kind": "harness_only"}, "ran": ran, "error": error})
            .to_string()
    };
    let timed = receipt(
        serde_json::json!(true),
        "timeout",
        "shell timed out after 5 ms",
    );
    let timeout = failed(ToolFailureReason::EffectFailed, Some(&timed))
        .unwrap_or_else(|error| panic!("timeout refused: {error}"));
    assert_eq!(timeout.status, ShellStatus::Timeout);
    assert_eq!(
        (text(&timeout), timeout.detail.as_deref()),
        ("slow", Some("shell timed out after 5 ms"))
    );

    // Both streams are kept, and an empty one is not quoted.
    for (stdout, output) in [("first", "first\nslow"), ("(empty)", "slow")] {
        let cause = format!("shell timed out after 5 ms\nStdout tail: {stdout}");
        let timed = receipt(serde_json::json!(true), "timeout", &cause);
        let timeout = failed(ToolFailureReason::EffectFailed, Some(&timed))
            .unwrap_or_else(|error| panic!("timeout refused: {error}"));
        assert_eq!(
            (text(&timeout), timeout.detail.as_deref()),
            (output, Some("shell timed out after 5 ms"))
        );
    }

    // A refusal that is no effect failure, a run that never started, and an
    // execution failure that only quotes the timeout words are all refusals.
    for (reason, raw) in [
        (ToolFailureReason::PlanMode, timed.clone()),
        (
            ToolFailureReason::EffectFailed,
            receipt(
                serde_json::json!(false),
                "timeout",
                "shell timed out after 5 ms",
            ),
        ),
        (
            ToolFailureReason::EffectFailed,
            receipt(
                serde_json::json!(true),
                "execution",
                "\"shell timed out after\" in a path",
            ),
        ),
    ] {
        match failed(reason, Some(&raw)) {
            Err(UserShellError::Refused { detail, .. }) => {
                assert!(detail.starts_with("shell failed ("), "{detail}");
                assert!(
                    !detail.contains("enforcement"),
                    "receipt JSON leaked: {detail}"
                );
            }
            other => panic!("not a refusal: {other:?}"),
        }
    }
    let stop = receipt(
        serde_json::json!(true),
        "execution",
        "shell cancelled; root exit observed",
    );
    let stopped = failed(ToolFailureReason::EffectFailed, Some(&stop))
        .unwrap_or_else(|error| panic!("stop refused: {error}"));
    assert_eq!(
        (stopped.status, text(&stopped)),
        (ShellStatus::Killed, "slow")
    );
}
