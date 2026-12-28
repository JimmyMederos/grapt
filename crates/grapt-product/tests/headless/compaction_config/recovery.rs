//! Summary failure recovery through the public prompt route.
use super::*;

/// An optional older product exercises a real downgrade using the same fixture.
fn restart_retained_reader(root: &Path, provider: SocketAddr) -> process_fixture::ManagedChild {
    let Some(product) = std::env::var_os("GRAPT_TEST_RETAINED_READER") else {
        return spawn(root, provider);
    };
    let mut command = grapt_service::launcher_environment::command(product);
    command
        .args(["serve", "--service"])
        .arg(root)
        .args(["--port", "0"])
        .env("GRAPT_TEST_CATALOG_ROOT", root)
        .env("GRAPT_TEST_HOME", root.join("home"))
        .env("GRAPT_CONFIG_DIR", root.join("global-config"))
        .env("GRAPT_LIVE_HEADLESS_LOOPBACK", format!("http://{provider}"));
    grapt_service::launcher_environment::scrub(&mut command);
    process_fixture::spawn_captured(root, &mut command)
}

/// A warm summary answer the compactor refuses: its root, blocks and stop.
type Refused = (&'static str, Vec<serde_json::Value>, &'static str);

#[test]
fn an_adaptive_warm_summary_preserves_the_prefix_and_retained_context(
) -> Result<(), Box<dyn std::error::Error>> {
    adaptive_warm_summary(None)
}

#[test]
fn a_truncated_anthropic_warm_summary_falls_back_cold() -> Result<(), Box<dyn std::error::Error>> {
    let partial = serde_json::json!({"type":"text", "text":"partial warm summary"});
    adaptive_warm_summary(Some((
        "summary-plan-truncated",
        vec![partial],
        "max_tokens",
    )))
}

/// A warm summary larger than the history cut (even with a refused tool call) falls back cold.
#[test]
fn a_warm_summary_without_progress_falls_back_cold() -> Result<(), Box<dyn std::error::Error>> {
    let text = serde_json::json!({"type":"text", "text":"a".repeat(60_000)});
    let tool = serde_json::json!({"type":"tool_use", "id":"toolu_warm_noprog", "name":"read", "input":{"path":"seed.txt"}});
    adaptive_warm_summary(Some((
        "summary-plan-no-progress",
        vec![text, tool],
        "tool_use",
    )))
}

fn adaptive_warm_summary(refused: Option<Refused>) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let truncate = refused.is_some();
    let root = root(
        refused
            .as_ref()
            .map_or("summary-plan-restart", |refused| refused.0),
    );
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    context_quality::configure_anthropic(&root, 1_000_000);
    for name in ["model-catalog.json", "anthropic-account-models.json"] {
        let path = root.join(name);
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("claude-live", "claude-opus-5-5"),
        )?;
    }
    set_compaction(
        &root,
        serde_json::json!({"model_auto_compact_token_limit": 150_000}),
    );
    fs::write(root.join("seed.txt"), text_lines(b'x', 36_000))?;
    let usage = |input: u64| {
        serde_json::json!({
            "input_tokens": input, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0
        })
    };
    let mut script = vec![context_quality::anthropic_read(
        "toolu_summary_seed",
        "seed.txt",
        usage(200_000),
    )];
    if let Some((_, blocks, stop)) = refused {
        let answer = context_quality::anthropic_stream(&blocks, stop, usage(200_000));
        script.push(Script::Raw(answer));
    }
    script.extend([
        context_quality::anthropic_text(
            "## Objective\n- preserve the retained rollback marker",
            usage(200_000),
        ),
        context_quality::anthropic_text("compacted answer", usage(1000)),
        context_quality::anthropic_text("continued after restart", usage(1000)),
    ]);
    let provider = ProviderFixture::start(script);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let (status, _) = request(
        address,
        "POST",
        &format!("/api/session/{session}/model"),
        r#"{"model":{"providerID":"anthropic","id":"claude-opus-5-5"}}"#,
    );
    assert_eq!(status, 204);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_summary_seed","text":"read the seed","delivery":"queue","resume":true}"#,
    );
    compaction_continuity::approve(address, &session, "toolu_summary_seed");
    permission_residuals::wait_session_idle(address, &session);
    let calls = 3 + usize::from(truncate);
    assert_eq!(provider.calls.load(Ordering::SeqCst), calls);
    let bodies = locked(&provider.bodies).clone();
    let plan = assert_summary_projection(&bodies, truncate)?;
    assert_eq!(summary_plans(&root)[0].0, serde_json::json!(plan));
    child.stop_after_witness(&root);
    drop(child);

    let mut restarted = restart_retained_reader(&root, provider.address);
    let address = await_ready(&root, &mut restarted);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_summary_resume","text":"continue the task","delivery":"queue","resume":true}"#,
    );
    // Prompt admission can return before the execution is visible as active.
    manual_compaction::assert_carried(&root, "msg_summary_resume", "session.execution.succeeded.1");
    permission_residuals::wait_session_idle(address, &session);
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(
        bodies.len(),
        calls + 1,
        "restart did not reach the provider"
    );
    assert!(
        bodies[calls].contains("preserve the retained rollback marker"),
        "restart did not load retained context"
    );
    restarted.stop_after_witness(&root);
    drop(restarted);
    Ok(())
}

fn assert_summary_projection(
    bodies: &[String],
    truncate: bool,
) -> Result<&'static str, Box<dyn std::error::Error>> {
    let coding: serde_json::Value = serde_json::from_str(&bodies[0])?;
    let summary: serde_json::Value = serde_json::from_str(&bodies[1])?;
    assert_eq!(coding["thinking"]["type"], "adaptive");
    assert_eq!(summary["thinking"], coding["thinking"]);
    assert_eq!(summary["system"], coding["system"]);
    assert_eq!(summary["tools"], coding["tools"]);
    assert!(summary["messages"]
        .as_array()
        .ok_or("summary messages")?
        .starts_with(coding["messages"].as_array().ok_or("coding messages")?));
    assert!(
        bodies[1].contains(SUMMARY_REQUEST),
        "no warm summary was sent"
    );
    let plan = if truncate {
        let cold: serde_json::Value = serde_json::from_str(&bodies[2])?;
        assert!(bodies[2].contains(SUMMARY_REQUEST));
        assert!(cold.get("thinking").is_none());
        assert!(cold.get("tools").is_none());
        assert!(!bodies[3].contains("partial warm summary"));
        "cold:warm-over-budget"
    } else {
        "warm"
    };
    Ok(plan)
}

#[test]
fn a_shape_refused_summary_recovers_on_the_next_input() {
    let (_, triggers, calls, history, summary_calls, stderr) = journey_sized(
        "config-summary-shape-recovery",
        limited(serde_json::json!({})),
        vec![
            seed_read(),
            Script::Refused {
                status: 400,
                body: r#"{"error":{"type":"invalid_request_error","message":"invalid request shape"}}"#,
            },
            // Keep the provider's measured usage above LIMIT on the next input.
            Script::Raw(concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"answered with intact context\"}\n\n",
                "data: {\"type\":\"response.output_text.done\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":45000,\"output_tokens\":4,\"total_tokens\":45004}}}\n\n"
            ).to_owned()),
            Script::SuccessText("## Objective\n- read the seed files"),
            Script::SuccessText("recovered answer"),
        ],
        false,
        READ_BYTES,
        Some("continue the task"),
        None,
    );
    assert_eq!((calls, summary_calls), (5, 2), "{stderr}");
    assert!(history.to_string().contains("answered with intact context"));
    assert_eq!(triggers, vec!["policyThreshold".to_owned()]);
    assert!(
        history["data"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| {
                row["type"] == "assistant"
                    && row["content"].as_array().is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part["type"] == "text" && part["text"] == "recovered answer"
                        })
                    })
            })),
        "the later input did not finish: {history}"
    );
}
