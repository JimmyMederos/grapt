//! Offline cleanup prunes an executed, settled session through the real binary.
use super::*;

#[test]
fn cleanup_sessions_finds_a_settled_executed_session_eligible() {
    let _journey = process_journey_custody();
    let root = root("cleanup-retention");
    prepare(&root, 120_000);
    unattended(&root);
    let provider = ProviderFixture::start(vec![Script::SuccessText("Settled answer.")]);
    let mut product = spawn(&root, provider.address);
    let address = await_ready(&root, &mut product);
    let current = create(address);
    let executed = create(address);
    json(
        address,
        "POST",
        &format!("/api/session/{executed}/prompt"),
        &serde_json::json!({"id":"msg_cleanup_retention","text":"finish","delivery":"queue","resume":true}).to_string(),
    );
    wait_calls(&provider.calls, 1);
    permission_residuals::wait_session_idle(address, &executed);
    product.stop_after_witness(&root);

    // Every event of the executed session now precedes the cutoff.
    thread::sleep(Duration::from_millis(20));
    let cutoff = grapt_types::ClockAuthority::now(&grapt_store::SystemClock)
        .as_millis()
        .saturating_sub(5);
    // The product's own launcher environment, as every fixture spawn uses.
    let output = grapt_service::launcher_environment::command(shipped_cli::product_binary())
        .arg("cleanup-sessions")
        .arg("--service")
        .arg(&root)
        .args([
            "--cutoff",
            &cutoff.to_string(),
            "--current-session",
            &current,
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("cleanup launch failed: {error}"));
    assert!(
        output.status.success(),
        "cleanup refused: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("cleanup report is not JSON: {error}"));
    let row = report["sessions"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["session"] == executed.as_str()))
        .unwrap_or_else(|| panic!("executed session absent from {report}"));
    assert_eq!(
        row["disposition"], "eligible",
        "a settled executed session must be prunable: {report}"
    );
    let _ = fs::remove_dir_all(&root);
}
