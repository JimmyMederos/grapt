//! Loopback recovery witnesses for the Context Compiler:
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
    prepare_model_inventory(&root, 70_000);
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
    let checkpoint_before = extract_checkpoint_message(&bodies[2]).ok_or("checkpoint before")?;
    assert!(checkpoint_before.contains("## Deterministic Compaction Checkpoint"));
    assert!(
        checkpoint_before.contains("call=call_config_a") && checkpoint_before.contains("artifact=")
    );
    assert!(checkpoint_before.contains(r#"history({"call":"call_config_a","artifact":""#));
    assert!(!bodies[2].contains(grapt_engine::continuation::retained_users::LEDGER_LABEL));
    assert!(bodies[3].contains(sentinel));
    assert_eq!(triggers(&root), vec!["policyThreshold".to_owned()]);
    assert_eq!(
        summary_plans(&root)[0].0,
        serde_json::json!("deterministic-fallback")
    );
    child.stop_after_witness(&root);
    drop(child);

    let (address, mut restarted) = spawn_compiler(&root, provider.address);
    send_prompt(address, &session, "msg_cc_fb_2", "continue after restart");
    permission_residuals::wait_session_idle(address, &session);
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 5);
    let checkpoint_after = extract_checkpoint_message(&bodies[4]).ok_or("checkpoint after")?;
    assert_eq!(checkpoint_after, checkpoint_before);
    assert!(!bodies[4].contains(grapt_engine::continuation::retained_users::LEDGER_LABEL));
    restarted.stop_after_witness(&root);
    drop(restarted);

    let usage = usage_report(&root, &session, "baseline")?;
    let cr = &usage["compaction_recovery"];
    assert_eq!(cr["diagnostics"]["mode"], serde_json::json!("compiler"));
    assert_eq!(cr["lifecycle"]["fallback_used"], serde_json::json!(1));
    assert_eq!(cr["lifecycle"]["unfittable"], serde_json::json!(0));
    assert_eq!(
        cr["diagnostics"]["counters"]["context_compaction_fallback_used"],
        serde_json::json!(1)
    );
    Ok(())
}

fn extract_checkpoint_message(raw_body: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(raw_body).ok()?;
    val["input"].as_array()?.iter().find_map(|item| {
        let content = item["content"].as_str()?;
        content
            .contains("## Deterministic Compaction Checkpoint")
            .then(|| content.to_owned())
    })
}

fn prepare_read_files(root: &Path, with_limit: bool) -> Result<(), Box<dyn std::error::Error>> {
    prepare(root, 120_000);
    if with_limit {
        set_compaction(
            root,
            serde_json::json!({"model_auto_compact_token_limit": LIMIT}),
        );
    }
    fs::write(root.join("a.txt"), text_lines(b'a', READ_BYTES))?;
    fs::write(root.join("b.txt"), text_lines(b'b', READ_BYTES))?;
    Ok(())
}

fn transient(status: u16) -> Script {
    Script::Refused {
        status,
        body: r#"{"error":{"message":"temporarily unavailable"}}"#,
    }
}

fn frame(event: serde_json::Value) -> String {
    format!("data: {event}\n\n")
}

fn rejected_stream() -> Script {
    use serde_json::json;
    let delta = |value: &str| frame(json!({"type":"response.output_text.delta","delta":value}));
    let mut stream = delta(&"x".repeat(65_537));
    stream.push_str(&delta("more").repeat(100));
    stream.push_str("data: {\"type\":\"response.output_text.done\"}\n\ndata: {\"type\":\"response.completed\"}\n\n");
    Script::Raw(stream)
}

fn tool_drain_cutoff() -> Script {
    use serde_json::json;
    let delta = |text: &str| {
        frame(json!({"type":"response.function_call_arguments.delta","item_id":"it","delta":text}))
    };
    Script::Raw([
        frame(json!({"type":"response.output_text.delta","delta":"Partial summary"})),
        frame(json!({"type":"response.output_text.done"})),
        frame(json!({"type":"response.output_item.added","item":{"type":"function_call","id":"it","call_id":"call_cut","name":"read"}})),
        delta(" ").repeat(64),
        delta(r#"{"path":"a.txt"}"#),
        frame(json!({"type":"response.function_call_arguments.done","item_id":"it"})),
        frame(json!({"type":"response.completed","response":{}})),
    ].concat())
}

#[test]
fn automatic_summary_retries_then_recovers_according_to_the_actual_window() {
    for (case, window, summaries, plan) in [
        (
            "retry",
            128_000,
            vec![
                transient(503),
                transient(429),
                Script::SuccessText("## Objective\nContinue reading."),
            ],
            Some("warm"),
        ),
        (
            "soft",
            128_000,
            vec![transient(429), transient(503), transient(503)],
            None,
        ),
        (
            "hard",
            70_000,
            vec![transient(503), transient(429), transient(503)],
            Some("deterministic-fallback"),
        ),
        ("oversize", 128_000, vec![Script::Output(56_000)], None),
        ("empty", 128_000, vec![Script::SuccessText("")], None),
        ("stream-cutoff", 128_000, vec![rejected_stream()], None),
        ("tool-cutoff", 128_000, vec![tool_drain_cutoff()], None),
        (
            "hard-stream-cutoff",
            70_000,
            vec![rejected_stream()],
            Some("deterministic-fallback"),
        ),
        (
            "no-shrink",
            128_000,
            vec![Script::Output(64_000), Script::Output(64_000)],
            None,
        ),
        (
            "hard-no-shrink",
            70_000,
            vec![Script::Output(64_000)],
            Some("deterministic-fallback"),
        ),
    ] {
        let expected = summaries.len();
        let mut scripts = vec![seed_read()];
        scripts.extend(summaries);
        scripts.push(Script::SuccessText("continued after summary"));
        let (bodies, triggers, calls, history, summary_calls, stderr) = journey_sized(
            &format!("compiler-pressure-{case}"),
            limited(serde_json::json!({})),
            scripts,
            false,
            READ_BYTES,
            None,
            Some(window),
        );
        assert_eq!(calls, expected + 2, "{case}: {stderr}");
        assert_eq!(summary_calls, expected, "{case}: {stderr}");
        assert!(bodies[1..=expected]
            .iter()
            .all(|body| body.contains(SUMMARY_REQUEST)));
        if case == "tool-cutoff" {
            assert!(stderr.contains("64-fragment drain bound"), "{stderr}");
        }
        let coding = &bodies[expected + 1];
        assert!(
            !coding.contains(SUMMARY_REQUEST)
                && history.to_string().contains("continued after summary"),
            "{case}: {history}"
        );
        let plans = PLANS.with(|last| last.borrow().clone());
        assert_eq!(plans, plan.as_slice(), "{case}");
        if plan.is_some() {
            assert_eq!(triggers, ["policyThreshold"]);
        } else {
            assert!(triggers.is_empty(), "{case}");
            assert!(
                coding.contains("call_config_a")
                    && coding.len() > 60_000
                    && !coding.contains("Deterministic Compaction Checkpoint"),
                "{case}"
            );
        }
        if plan == Some("deterministic-fallback") {
            assert!(extract_checkpoint_message(coding).is_some());
            assert!(history["data"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| {
                    row["metadata"]["deterministicFallback"] == true
                        && row["summary"].as_str().is_some_and(|text| {
                            text.contains("continued with a limited checkpoint")
                        })
                })));
        }
    }
}

fn overflow() -> Script {
    Script::Refused {
        status: 400,
        body: r#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"context length exceeded"}}"#,
    }
}

fn assert_overflow_checkpoint(history: &serde_json::Value) {
    assert_eq!(
        PLANS.with(|last| last.borrow().clone()),
        ["deterministic-fallback"]
    );
    assert!(history
        .to_string()
        .contains("continued with a limited checkpoint"));
    assert!(history.to_string().contains("continued after overflow"));
}

/// The native attempt and three transient text failures spend the entire
/// Step budget. An immediate refusal leaves two calls for the later overflow.
#[test]
fn deferred_policy_preserves_the_overflow_rebuild_without_extra_summary_calls() {
    for exhausted in [true, false] {
        let mut scripts = vec![seed_read(), summary_refused()];
        if exhausted {
            scripts.extend([transient(503), transient(429), transient(503)]);
        } else {
            scripts.push(summary_refused());
        }
        let coding_index = scripts.len();
        scripts.push(overflow());
        if !exhausted {
            // The native request exceeds the refused body size. The two
            // remaining slots permit a single retry of the cold summary.
            scripts.extend([transient(503), transient(429)]);
        }
        scripts.push(Script::SuccessText("continued after overflow"));
        let (bodies, triggers, calls, history, summaries, stderr) = journey_sized(
            &format!("compiler-defer-overflow-{exhausted}"),
            limited(serde_json::json!({"server_side":true})),
            scripts,
            false,
            READ_BYTES,
            None,
            Some(128_000),
        );
        assert_eq!((calls, summaries), (7, 4), "{stderr}");
        let coding = &bodies[coding_index];
        assert!(coding.len() > 60_000 && !coding.contains(SUMMARY_REQUEST));
        assert!(bodies[coding_index + 1..6]
            .iter()
            .all(|body| body.contains(SUMMARY_REQUEST)));
        assert_eq!(triggers, ["contextOverflow"]);
        assert_overflow_checkpoint(&history);
    }
}

#[test]
fn progressively_smaller_summary_requests_recover_according_to_pressure() {
    for (window, hard) in [(128_000, false), (70_000, true)] {
        let mut scripts = vec![seed_read()];
        scripts.extend((0..5).map(|_| {
            Script::ForRequest(|body| {
                if body.contains(SUMMARY_REQUEST) {
                    overflow()
                } else {
                    Script::SuccessText("continued after size refusal")
                }
            })
        }));
        let (bodies, triggers, calls, history, summaries, stderr) = journey_sized(
            &format!("compiler-shrink-{window}"),
            limited(serde_json::json!({"server_side":false})),
            scripts,
            false,
            READ_BYTES,
            None,
            Some(window),
        );
        assert!((1..=4).contains(&summaries), "{stderr}");
        assert_eq!(calls, summaries + 2, "{stderr}");
        assert!(
            history.to_string().contains("continued after size refusal"),
            "{stderr}"
        );
        assert_eq!(triggers.len(), usize::from(hard));
        assert_eq!(
            history
                .to_string()
                .contains("continued with a limited checkpoint"),
            hard
        );
        if !hard {
            assert!(bodies[summaries + 1].len() > 60_000);
        }
    }
}

/// The text is shorter than the cut, but encoding the quotes doubles its
/// wire size. The provider's refusal makes this hard even in a large window.
#[test]
fn overflow_replaces_a_summary_that_grows_on_the_wire() {
    let quotes = Box::leak("\"".repeat(40_000).into_boxed_str());
    let (bodies, triggers, calls, history, summaries, stderr) = journey_sized(
        "compiler-wire-growth",
        Some(serde_json::json!({"auto":false, "server_side":false})),
        vec![
            seed_read(),
            overflow(),
            Script::SuccessText(quotes),
            Script::SuccessText("continued after overflow"),
        ],
        false,
        READ_BYTES,
        None,
        Some(128_000),
    );
    assert_eq!((calls, summaries), (4, 1), "{stderr}");
    assert_eq!(triggers, ["contextOverflow"]);
    assert!(bodies[2].contains(SUMMARY_REQUEST));
    // The refused-body safeguard may also trim the immediate retry. The
    // checkpoint and its public notice must survive in the durable session.
    assert!(stderr.contains("the summary would not shrink the request"));
    assert_overflow_checkpoint(&history);
}

fn assert_did_not_fit_fallback() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("cc-pr8-did-not-fit-fb");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare_read_files(&root, true)?;
    prepare_model_inventory(&root, 70_000);
    let provider = ProviderFixture::start(vec![
        seed_read(),
        Script::Output(56_000),
        Script::SuccessText("recovered from over-budget summary"),
    ]);
    let (address, mut child) = spawn_compiler(&root, provider.address);
    let session = create(address);
    send_prompt(address, &session, "msg_dnf_1", "Read a.txt and b.txt.");
    let calls: Vec<_> = READS.iter().map(|(c, _)| *c).collect();
    compaction_continuity::approve_batch(address, &session, &calls);
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    assert_eq!(
        summary_plans(&root)[0].0,
        serde_json::json!("deterministic-fallback")
    );
    let usage = usage_report(&root, &session, "baseline")?;
    assert_eq!(
        usage["compaction_recovery"]["lifecycle"]["fallback_used"],
        serde_json::json!(1)
    );
    Ok(())
}

fn assert_non_activating_gate(mode: &str, manual: bool) -> Result<(), Box<dyn std::error::Error>> {
    let root = root(&format!("cc-pr8-no-fb-{mode}-{manual}"));
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare_read_files(&root, !manual)?;
    if !manual {
        prepare_model_inventory(&root, 70_000);
    }
    let scripts = if manual {
        vec![
            seed_read(),
            Script::SuccessText("read done"),
            transient(503),
            Script::SuccessText("continued after manual failure"),
        ]
    } else {
        vec![
            seed_read(),
            summary_refused(),
            Script::SuccessText("unused"),
        ]
    };
    let provider = ProviderFixture::start(scripts);
    let mut child =
        process_fixture::spawn_with(&root, provider.address, &[("GRAPT_CONTEXT_COMPILER", mode)]);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    send_prompt(address, &session, "msg_nf_1", "Read a.txt and b.txt.");
    let calls: Vec<_> = READS.iter().map(|(c, _)| *c).collect();
    compaction_continuity::approve_batch(address, &session, &calls);
    permission_residuals::wait_session_idle(address, &session);
    if manual {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/compact"),
            "{}",
        );
        send_prompt(address, &session, "msg_nf_manual", "Continue");
        manual_compaction::assert_carried(&root, "msg_nf_manual", "session.execution.succeeded.1");
        permission_residuals::wait_session_idle(address, &session);
    }
    child.stop_after_witness(&root);
    assert!(triggers(&root).is_empty(), "mode={mode} manual={manual}");
    let bodies = locked(&provider.bodies);
    assert_eq!(
        bodies
            .iter()
            .filter(|body| body.contains(SUMMARY_REQUEST))
            .count(),
        1
    );
    assert_eq!(bodies.len(), if manual { 4 } else { 2 });
    Ok(())
}

#[test]
fn hard_pressure_cannot_bypass_account_failures() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for (status, body) in [
        (401, r#"{"error":{"code":"invalid_api_key"}}"#),
        (429, r#"{"error":{"code":"insufficient_quota"}}"#),
        (429, r#"{"error":{"type":"usage_limit_reached"}}"#),
    ] {
        let root = root("compiler-account-failure");
        let _cleanup = terminal_coordination::RootCleanup(root.clone());
        prepare_read_files(&root, true)?;
        prepare_model_inventory(&root, 70_000);
        let provider = ProviderFixture::start(vec![seed_read(), Script::Refused { status, body }]);
        let (address, mut child) = spawn_compiler(&root, provider.address);
        let session = create(address);
        send_prompt(address, &session, "msg_account", "Read a.txt and b.txt.");
        compaction_continuity::approve_batch(address, &session, &READS.map(|(call, _)| call));
        manual_compaction::assert_carried(&root, "msg_account", "session.execution.failed.1");
        child.stop_after_witness(&root);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2, "{body}");
        assert!(triggers(&root).is_empty());
    }
    Ok(())
}

fn assert_interrupt_aborts_without_fallback() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("cc-pr8-interrupt-fb");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare_read_files(&root, true)?;
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let provider = ProviderFixture::start(vec![
        seed_read(),
        Script::HeldOutput {
            bytes: 64,
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
    ]);
    let (address, mut child) = spawn_compiler(&root, provider.address);
    let session = create(address);
    send_prompt(address, &session, "msg_int_1", "Read a.txt and b.txt.");
    let calls: Vec<_> = READS.iter().map(|(c, _)| *c).collect();
    compaction_continuity::approve_batch(address, &session, &calls);
    entered.wait();
    let (status, _) = request(
        address,
        "POST",
        &format!("/api/session/{session}/interrupt"),
        "{}",
    );
    assert_eq!(status, 204);
    release.wait();
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    assert!(triggers(&root).is_empty());
    Ok(())
}

#[test]
fn compiler_did_not_fit_fallback_baseline_manual_and_interrupt_gates(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    assert_did_not_fit_fallback()?;
    assert_non_activating_gate("baseline", false)?;
    assert_non_activating_gate("off", false)?;
    assert_non_activating_gate("compiler", true)?;
    assert_interrupt_aborts_without_fallback()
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

#[test]
fn user_compiler_setting_reaches_durable_accounting_without_an_environment_override(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("compiler-profile");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    set_compiler(&root, "on")?;
    let provider = ProviderFixture::start(vec![Script::SuccessText("ok")]);
    let mut child = process_fixture::spawn_with(&root, provider.address, &[]);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    send_prompt(address, &session, "msg_compiler_profile", "hello");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    let usage = usage_report(&root, &session, "baseline")?;
    assert_eq!(
        usage["compaction_recovery"]["diagnostics"]["mode"],
        "compiler"
    );
    Ok(())
}
