//! Steering preserves permission provenance within its execution.
use super::*;
use client_allowance::CLI_REQUEST_ALLOWANCE as ALLOW;
use permission_residuals::{wait_session_idle, wait_tool_ask, wait_until, SETTLE_POLL as POLL};

const REFUSAL: &str = "tool permission names a different originating input";

#[test]
fn a_rejected_permission_after_steering_cannot_poison_the_chain_or_next_input() -> TestResult {
    let _journey = process_journey_custody();
    let perm = serde_json::json!({"*":"allow", "read":"ask"});
    let (root, provider, child, addr, sid) =
        setup_with_permission("step-permission-steer", false, &[], perm)?;
    let _approver = approval::Attachment::open(addr, "*");
    submit(addr, &sid, "msg_step_permission_steer", FIRST);
    fs::write(workspace_dir(&root).join("step-release"), "release")?;
    let path = format!("/api/session/{sid}/permission");
    let ask = wait_tool_ask("call_second_step", || json(addr, "GET", &path, ""));
    let late = submit(addr, &sid, "msg_steer_after_ask", "after");
    assert_eq!(late["data"]["delivery"], "steer");
    answer(addr, &path, &ask, "reject")?;
    wait_calls(&provider, addr, &sid, 3);
    submit(addr, &sid, "msg_after_permission", "continue");
    wait_calls(&provider, addr, &sid, 4);
    assert_eq!(ask["source"]["messageID"], "msg_step_initial");
    forge(&root, &sid, "call_second_step", "msg_step_permission_steer")?;
    let (mut child, addr) = restart(&root, &provider, child);
    provider.append(vec![Script::SuccessText("AFFECTED_HISTORY_REOPENED")]);
    submit(addr, &sid, "msg_affected_reopened", "continue");
    wait_calls(&provider, addr, &sid, 5);
    provider.append(vec![Script::SuccessText("FOREIGN_SOURCE_WAS_ACCEPTED")]);
    for (forged, next) in [
        ("msg_steer_after_ask", "msg_late_steer_permission"),
        ("msg_after_permission", "msg_foreign_permission"),
        ("msg_never_promoted", "msg_unknown_permission"),
    ] {
        let log = root.join("product-stderr-1.log");
        let start = fs::read_to_string(&log)?.len();
        forge(&root, &sid, "call_second_step", forged)?;
        submit(addr, &sid, next, "continue");
        let hit = wait_until(ALLOW, POLL, || {
            fs::read_to_string(&log).is_ok_and(|l| l[start..].contains(REFUSAL))
        });
        assert!(hit.is_some(), "{forged} was not refused");
        wait_calls(&provider, addr, &sid, 5);
    }
    child.stop_after_witness(&root);
    process_fixture::cleanup(&workspace_dir(&root));
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn a_steer_promoted_after_an_answer_keeps_its_approval_usable_after_restart() -> TestResult {
    for reply in ["once", "reject"] {
        let _journey = process_journey_custody();
        let root = root(&format!("step-steered-approval-{reply}"));
        let ws = workspace_dir(&root);
        fs::create_dir_all(&ws)?;
        prepare(&root, 90_000);
        unattended(&root);
        let mut cfg: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("grapt.jsonc"))?)?;
        cfg["permission"] = serde_json::json!({"*":"allow", "read":"ask"});
        fs::write(root.join("grapt.jsonc"), serde_json::to_vec(&cfg)?)?;
        fs::write(ws.join("steered.txt"), "steered read")?;
        let entered = Arc::new(terminal_coordination::Phase::new());
        let release = Arc::new(terminal_coordination::Phase::new());
        let (e2, r2) = (Arc::clone(&entered), Arc::clone(&release));
        let provider = ProviderFixture::start(vec![
            Script::SuccessText("EARLIER"),
            Script::HeldTerminalOutput {
                bytes: 64,
                entered: e2,
                release: r2,
            },
            Script::ToolRead {
                call: "call_steered_read",
                path: "steered.txt",
            },
            Script::SuccessText("STEERED"),
            Script::SuccessText("FOLLOW_UP"),
            Script::SuccessText("RESTARTED"),
        ]);
        let mut child = process_fixture::spawn_controlled_with(&root, provider.address, &[]);
        let addr = await_ready(&root, &mut child);
        let sid = create_in(addr, &ws);
        let approver = approval::Attachment::open(addr, "*");
        submit(addr, &sid, "msg_earlier_exec", "earlier");
        wait_calls(&provider, addr, &sid, 1);
        submit(addr, &sid, "msg_steered_first", "answer first");
        entered.wait("first answer entered", &provider.stop)?;
        let steered = submit(addr, &sid, "msg_steered_second", "read steered.txt");
        assert_eq!(steered["data"]["delivery"], "steer");
        release.release();
        let asks = format!("/api/session/{sid}/permission");
        let ask = wait_tool_ask("call_steered_read", || json(addr, "GET", &asks, ""));
        assert_eq!(ask["source"]["messageID"], "msg_steered_second");
        answer(addr, &asks, &ask, reply)?;
        wait_calls(&provider, addr, &sid, 4);
        let started: i64 = db(&root)?.query_row(
            "SELECT COUNT(*) FROM event WHERE aggregate_id=?1 AND type='session.execution.started.1'",
            [&sid], |r| r.get(0),
        )?;
        assert_eq!(started, 2, "steered inputs must share execution 2");
        submit(addr, &sid, "msg_steered_follow_up", "follow up");
        wait_calls(&provider, addr, &sid, 5);
        drop(approver);
        let (mut child, addr) = restart(&root, &provider, child);
        submit(addr, &sid, "msg_steered_restarted", "after restart");
        wait_calls(&provider, addr, &sid, 6);
        provider.append(vec![Script::SuccessText("EARLIER_SOURCE_WAS_ACCEPTED")]);
        let log = root.join("product-stderr-1.log");
        let start = fs::read_to_string(&log)?.len();
        forge(&root, &sid, "call_steered_read", "msg_earlier_exec")?;
        submit(addr, &sid, "msg_earlier_forged", "continue");
        let hit = wait_until(ALLOW, POLL, || {
            fs::read_to_string(&log).is_ok_and(|l| l[start..].contains(REFUSAL))
        });
        assert!(hit.is_some(), "earlier execution input was not refused");
        wait_calls(&provider, addr, &sid, 6);
        child.stop_after_witness(&root);
        process_fixture::cleanup(&ws);
        process_fixture::cleanup(&root);
    }
    Ok(())
}

fn restart(
    root: &Path,
    provider: &ProviderFixture,
    mut child: process_fixture::ManagedChild,
) -> (process_fixture::ManagedChild, SocketAddr) {
    child.stop_after_witness(root);
    drop(child);
    let mut child = process_fixture::spawn_controlled_with(root, provider.address, &[]);
    let addr = await_ready(root, &mut child);
    (child, addr)
}

fn wait_calls(provider: &ProviderFixture, addr: SocketAddr, sid: &str, calls: usize) {
    let ok = wait_until(ALLOW, POLL, || {
        provider.calls.load(Ordering::SeqCst) >= calls
    });
    assert!(ok.is_some(), "provider request {calls} not sent");
    wait_session_idle(addr, sid);
    assert_eq!(provider.calls.load(Ordering::SeqCst), calls);
}

fn answer(addr: SocketAddr, asks: &str, ask: &serde_json::Value, reply: &str) -> TestResult {
    let id = ask["id"].as_str().ok_or("permission identity missing")?;
    let body = format!(r#"{{"reply":"{reply}"}}"#);
    let (status, out) = request(addr, "POST", &format!("{asks}/{id}/reply"), &body);
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&out));
    Ok(())
}

fn db(root: &Path) -> rusqlite::Result<rusqlite::Connection> {
    let c = rusqlite::Connection::open(root.join("database.sqlite3"))?;
    c.busy_timeout(Duration::from_secs(5))?;
    Ok(c)
}

fn forge(root: &Path, sid: &str, call: &str, forged: &str) -> TestResult {
    let sql = "UPDATE event SET data=json_set(data, '$.source.messageID', ?1) \
               WHERE aggregate_family='session' AND aggregate_id=?2 \
               AND type='permission.asked.2' AND json_extract(data, '$.source.callID')=?3";
    assert_eq!(
        db(root)?.execute(sql, rusqlite::params![forged, sid, call])?,
        1
    );
    Ok(())
}
