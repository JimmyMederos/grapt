//! A native fetch asks under `webfetch`, not its tool name. Once answered,
//! the call must replay into the next step and the Session snapshot rather
//! than read as a tool identity that conflicts with its permission, and no
//! client-made ask may claim that call.
use super::*;

#[test]
fn an_answered_web_fetch_replays_into_the_next_step_and_the_snapshot() {
    let _journey = process_journey_custody();
    let root = root("web-fetch-replay");
    prepare(&root, 120_000);
    attended(&root);
    let url = serde_json::json!({"url": "https://fetch.example/page"});
    let provider = ProviderFixture::start(vec![
        Script::Raw(skill_activation::tool_call(
            "call_web_fetch",
            "web_fetch",
            url,
        )),
        Script::SuccessText("fetched"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    let prompt = serde_json::json!({"id": "msg_fetch", "text": "fetch it", "delivery": "queue", "resume": true});
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &prompt.to_string(),
    );
    let ask = write_overwrite::asked(address, &session, "call_web_fetch");
    assert_eq!(ask["action"], "webfetch", "{ask}");
    write_overwrite::reply(address, &session, &ask, "once");
    permission_residuals::wait_session_idle(address, &session);
    // A client cannot record a second ask for the Session's own call.
    let forged =
        serde_json::json!({"action": "webfetch", "resources": ["x"], "source": ask["source"]});
    let endpoint = format!("/api/session/{session}/permission");
    let (status, body) = request(address, "POST", &endpoint, &forged.to_string());
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("create the ask without `source`"), "{body}");

    // The Session snapshot serves, and the second step was planned with the
    // answered fetch in its history.
    let path = format!("/api/session/{session}/snapshot");
    let (status, body) = request(address, "GET", &path, "");
    let steps = provider.calls.load(Ordering::SeqCst);
    let body = String::from_utf8_lossy(&body);
    assert_eq!((status, steps), (200, 2), "{body}");
    assert!(locked(&provider.bodies)[1].contains("call_web_fetch"));

    child.stop_after_witness(&root);
    drop(child);
    process_fixture::cleanup(&root);
}
