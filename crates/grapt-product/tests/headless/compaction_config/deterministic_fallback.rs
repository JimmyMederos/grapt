//! Loopback stress witnesses for Context Compiler Wave 2 PR 8:
//! deterministic fallback + decayed `call_id`/`artifact_id` receipts +
//! `history({"artifact":...})` recovery + restart + `ContextUnfittable` +
//! `--context-compiler` durable mode provenance.

use super::*;

fn usage_report(
    root: &Path,
    session: &str,
    env_mode: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let out = grapt_service::launcher_environment::command(env!("CARGO_BIN_EXE_grapt-server"))
        .args(["usage", "--service"])
        .arg(root)
        .args(["--session", session])
        .env("GRAPT_CONTEXT_COMPILER", env_mode)
        .output()?;
    assert!(
        out.status.success(),
        "usage failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn recover_artifact_script(body: &str) -> Script {
    let art = body.find("artifact=").and_then(|pos| {
        let rest = &body[pos + 9..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(rest.len());
        (!rest[..end].is_empty()).then(|| rest[..end].to_owned())
    });
    match art {
        Some(artifact) => Script::ToolHistoryInput {
            call: "call_recover_artifact",
            arguments: serde_json::json!({ "artifact": artifact, "offset": 0, "limit": 256 }),
        },
        None => Script::SuccessText("missing artifact receipt"),
    }
}

fn spawn_compiler(root: &Path, addr: SocketAddr) -> (SocketAddr, process_fixture::ManagedChild) {
    let mut child =
        process_fixture::spawn_with(root, addr, &[("GRAPT_CONTEXT_COMPILER", "compiler")]);
    let ready = await_ready(root, &mut child);
    (ready, child)
}

fn summary_refused() -> Script {
    Script::Refused {
        status: 400,
        body: r#"{"error":{"type":"invalid_request_error","message":"summarizer refused"}}"#,
    }
}

fn send_prompt(address: SocketAddr, session: &str, id: &str, text: &str) {
    let body = serde_json::json!({"id": id, "text": text, "delivery": "queue", "resume": true});
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &body.to_string(),
    );
}

#[test]
fn compiler_fallback_emits_decayed_receipts_recovers_artifact_and_survives_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("cc-pr8-deterministic-fallback");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    set_compaction(
        &root,
        serde_json::json!({"model_auto_compact_token_limit": LIMIT}),
    );
    let sentinel = "PR8_ARTIFACT_RECOVERY_SENTINEL_918273";
    let mut body_a = format!("{sentinel}\n").into_bytes();
    body_a.extend_from_slice(&text_lines(b'a', READ_BYTES));
    fs::write(root.join("a.txt"), body_a)?;
    fs::write(root.join("b.txt"), text_lines(b'b', READ_BYTES))?;
    let provider = ProviderFixture::start(vec![
        seed_read(),
        summary_refused(),
        Script::ForRequest(recover_artifact_script),
        Script::SuccessText("recovered after deterministic fallback"),
        Script::SuccessText("restarted follow-up ok"),
    ]);
    let (address, mut child) = spawn_compiler(&root, provider.address);
    let session = create(address);
    send_prompt(address, &session, "msg_cc_fb_1", "Inspect a.txt and b.txt.");
    let calls: Vec<_> = READS.iter().map(|(call, _)| *call).collect();
    compaction_continuity::approve_batch(address, &session, &calls);
    compaction_continuity::approve(address, &session, "call_recover_artifact");
    permission_residuals::wait_session_idle(address, &session);

    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 4);
    assert!(bodies[1].contains(SUMMARY_REQUEST));
    assert!(bodies[2].contains("## Deterministic Compaction Checkpoint"));
    assert!(bodies[2].contains("call=call_config_a") && bodies[2].contains("artifact="));
    assert!(
        bodies[2].contains("history({\\\"call\\\":\\\"call_config_a\\\",\\\"artifact\\\":\\\"")
            || bodies[2].contains(r#"history({"call":"call_config_a","artifact":""#)
    );
    assert!(bodies[3].contains(sentinel));
    assert_eq!(triggers(&root), vec!["policyThreshold".to_owned()]);
    assert_eq!(
        summary_plans(&root)[0].0,
        serde_json::json!("deterministic-fallback")
    );
    let start = bodies[2]
        .find("## Deterministic Compaction Checkpoint")
        .ok_or("checkpoint")?;
    let checkpoint_prefix = bodies[2][start..start + 240.min(bodies[2].len() - start)].to_owned();
    child.stop_after_witness(&root);
    drop(child);

    let (address, mut restarted) = spawn_compiler(&root, provider.address);
    send_prompt(address, &session, "msg_cc_fb_2", "continue after restart");
    permission_residuals::wait_session_idle(address, &session);
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 5);
    assert!(bodies[4].contains(&checkpoint_prefix));
    restarted.stop_after_witness(&root);
    drop(restarted);

    let usage = usage_report(&root, &session, "baseline")?;
    let cr = &usage["compaction_recovery"];
    assert_eq!(cr["diagnostics"]["mode"], serde_json::json!("compiler"));
    assert!(cr["lifecycle"]["fallback_used"].as_u64().unwrap_or(0) >= 1);
    assert!(
        cr["diagnostics"]["counters"]["context_compaction_fallback_used"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    Ok(())
}

#[test]
fn compiler_fallback_returns_context_unfittable_when_protected_minimum_overflows(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("cc-pr8-unfittable-fallback");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 500_000);
    prepare_model_inventory(&root, 49_152);
    let seed_turn = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"turn 1 complete\"}\n\n\
         data: {\"type\":\"response.output_text.done\"}\n\n\
         data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":26000,\"output_tokens\":4,\"total_tokens\":26004}}}\n\n";
    let provider = ProviderFixture::start(vec![
        Script::Raw(seed_turn.to_owned()),
        summary_refused(),
        Script::SuccessText("unreachable"),
    ]);
    let (address, mut child) = spawn_compiler(&root, provider.address);
    let session = create(address);
    send_prompt(address, &session, "msg_cc_unfit_1", "seed turn");
    permission_residuals::wait_session_idle(address, &session);
    let huge = format!("PROTECTED_MINIMUM_OVERFLOW: {}", "z".repeat(16_000));
    send_prompt(address, &session, "msg_cc_unfit_2", &huge);
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    drop(child);

    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert!(triggers(&root).is_empty());
    assert_eq!(
        context_quality::step_failures(&root),
        vec!["context-unfittable"],
    );
    let usage = usage_report(&root, &session, "baseline")?;
    let cr = &usage["compaction_recovery"];
    assert_eq!(cr["diagnostics"]["mode"], serde_json::json!("compiler"));
    assert_eq!(cr["lifecycle"]["unfittable"], serde_json::json!(1));
    assert_eq!(
        cr["diagnostics"]["counters"]["context_compaction_unfittable"],
        serde_json::json!(1)
    );
    Ok(())
}

#[test]
fn context_compiler_cli_flag_persists_durable_mode_over_ambient_env(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for (flag_mode, ambient_env) in [("compiler", "baseline"), ("baseline", "compiler")] {
        let root = root(&format!("cc-pr8-cli-mode-{flag_mode}"));
        let _cleanup = terminal_coordination::RootCleanup(root.clone());
        prepare(&root, 120_000);
        let provider = ProviderFixture::start(vec![Script::SuccessText("ok")]);
        let output = Command::new(shipped_cli::cli_binary())
            .args(["run", "--embedded", "--service"])
            .arg(&root)
            .arg("--product")
            .arg(shipped_cli::product_binary())
            .args([
                "--context-compiler",
                flag_mode,
                "--jsonl",
                "--new",
                "--prompt",
                "hello",
            ])
            .env("GRAPT_CONTEXT_COMPILER", ambient_env)
            .env("GRAPT_TEST_CATALOG_ROOT", &root)
            .env("GRAPT_TEST_HOME", root.join("home"))
            .env("GRAPT_CONFIG_DIR", root.join("global-config"))
            .env(
                "GRAPT_LIVE_HEADLESS_LOOPBACK",
                format!("http://{}", provider.address),
            )
            .output()?;
        assert!(
            output.status.success(),
            "run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let conn = rusqlite::Connection::open_with_flags(
            root.join("database.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let session: String = conn.query_row("SELECT aggregate_id FROM event WHERE aggregate_family = 'session' ORDER BY seq LIMIT 1", [], |r| r.get(0))?;
        let usage = usage_report(&root, &session, ambient_env)?;
        assert_eq!(
            usage["compaction_recovery"]["diagnostics"]["mode"],
            serde_json::json!(flag_mode)
        );
    }
    Ok(())
}
