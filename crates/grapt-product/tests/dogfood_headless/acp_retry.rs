//! A provider retry after an ACP client already holds the first attempt's
//! text: the real service ends the live stream when it discards the attempt,
//! and the client is told the answer restarts and receives the retry's text.
#![cfg(unix)]

use super::acp_process::{now, AcpObserved, AcpProcess, ACP_FRAMES};
use super::*;

#[test]
fn an_acp_turn_retried_after_delivered_text_restarts_its_answer() {
    let _journey = process_journey_custody();
    let root = root("acp-retry-restart");
    prepare(&root, 200_000);
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let provider = ProviderFixture::start(vec![
        Script::PartialThenHeldDisconnect {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Script::SuccessText("the retried answer"),
    ]);
    let deadline = now() + Duration::from_secs(90);
    let mut acp = AcpProcess::start(&root, provider.address, ACP_FRAMES);
    let mut observed = AcpObserved::default();
    let outcome = (|| {
        acp.request(
            1,
            "initialize",
            serde_json::json!({"protocolVersion": 1, "clientCapabilities": {}}),
            deadline,
            &mut observed,
        )?;
        let session = acp.request(
            2,
            "session/new",
            serde_json::json!({"cwd": root, "mcpServers": []}),
            deadline,
            &mut observed,
        )?;
        let session = session["sessionId"]
            .as_str()
            .ok_or("no sessionId")?
            .to_owned();
        let params = serde_json::json!({"sessionId": session, "prompt": [{"type": "text", "text": "answer"}]});
        // The attempt drops only once the client holds its partial text.
        let result = acp.request_observing(
            3,
            "session/prompt",
            params,
            deadline,
            &mut observed,
            |row| {
                if row["params"]["update"]["content"]["text"] == "visible partial" {
                    release.store(true, Ordering::SeqCst);
                }
            },
        )?;
        Ok::<String, String>(result["stopReason"].as_str().unwrap_or_default().to_owned())
    })();
    acp.cleanup();
    drop(acp);
    let calls = provider.calls.load(Ordering::SeqCst);
    drop(provider);
    process_fixture::cleanup(&root);
    assert_eq!(outcome.as_deref(), Ok("end_turn"), "{observed:?}");
    assert!(
        release.load(Ordering::SeqCst),
        "the client never received the first attempt's text: {observed:?}"
    );
    assert_eq!(calls, 2, "exactly one retry");
    let text = observed.texts.concat();
    let restart = text
        .find("the response restarts here")
        .ok_or_else(|| format!("no restart notice: {text}"));
    let answer = text
        .find("the retried answer")
        .ok_or_else(|| format!("no retried text: {text}"));
    assert!(
        restart < answer,
        "the retry's text must follow its restart notice: {text}"
    );
}
