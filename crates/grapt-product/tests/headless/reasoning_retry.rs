//! SC-REL-02c: a drop after finished reasoning retries; the model re-thinks.
use super::*;

#[test]
fn sc_rel_02c_a_drop_after_finished_reasoning_retries_the_same_request() {
    retry(
        Script::FinishedReasoningThenDrop,
        Script::SuccessText("answered after re-thinking"),
        false,
    );
}

#[test]
fn long_reasoning_retries_the_same_request_and_preserves_the_second_attempt() {
    let summaries = |text: &str| {
        let block = format!(
            "data: {{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"{text}\"}}\n\n\
             data: {{\"type\":\"response.reasoning_summary_text.done\"}}\n\n"
        );
        vec![block.into_bytes(); 48]
    };
    let mut answer = summaries("fresh thought");
    answer.push(concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"answered after re-thinking\"}\n\n",
        "data: {\"type\":\"response.output_text.done\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
    ).as_bytes().to_vec());
    retry(
        Script::RawChunks(summaries("first thought")),
        Script::RawChunks(answer),
        true,
    );
}

fn retry(first: Script, second: Script, long: bool) {
    let _journey = process_journey_custody();
    let root = root(if long {
        "long-reasoning-retry"
    } else {
        "reasoning-retry"
    });
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 150_000);
    let provider = ProviderFixture::start(vec![first, second]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let service = root.to_string_lossy().into_owned();
    let run = super::cli_continuity::cli(
        &root,
        &[
            "run",
            "--service",
            &service,
            "--session",
            &session,
            "--prompt",
            "go",
        ],
    );
    assert_eq!(
        run.code,
        Some(0),
        "the retried Step must succeed: {}",
        run.stdout
    );
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2,
        "exactly one retry"
    );
    {
        let bodies = locked(&provider.bodies);
        assert_eq!(
            bodies[0], bodies[1],
            "the retry must resend the dropped attempt's request unchanged"
        );
    }
    let history = json(
        address,
        "GET",
        &format!("/api/session/{session}/message?order=asc&limit=50"),
        "",
    )
    .to_string();
    assert!(history.contains("answered after re-thinking"), "{history}");
    assert!(!history.contains("first thought"), "{history}");
    assert!(!history.contains("half an answer"), "{history}");
    if long {
        assert_eq!(history.matches("fresh thought").count(), 48, "{history}");
    }
    child.stop_after_witness(&root);
}
