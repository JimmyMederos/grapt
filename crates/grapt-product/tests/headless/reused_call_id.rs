//! A provider that issues a tool call id an earlier turn already used must
//! not leave the Session unable to plan another turn.
use super::*;
use serde_json::{json as value, Value};

/// The function-call ids and their outputs' ids, in request order.
fn exchanges(body: &serde_json::Value) -> (Vec<String>, Vec<(String, String)>) {
    let items = body["input"].as_array().cloned().unwrap_or_default();
    let field = |item: &serde_json::Value, key: &str| item[key].as_str().unwrap_or("").to_owned();
    let calls = items
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| field(item, "call_id"))
        .collect();
    let outputs = items
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| (field(item, "call_id"), item["output"].to_string()))
        .collect();
    (calls, outputs)
}

fn bypass(address: SocketAddr, session: &str) {
    let path = format!("/api/session/{session}/preset");
    assert_eq!(
        request(address, "POST", &path, r#"{"preset":"bypass"}"#).0,
        204
    );
}

#[test]
fn a_reused_provider_call_id_keeps_every_later_turn_plannable() {
    let _journey = process_journey_custody();
    let root = root("reused-call-id");
    prepare(&root, 200_000);
    for (name, text) in [("a.txt", "alpha contents"), ("b.txt", "beta contents")] {
        fs::write(root.join(name), text)
            .unwrap_or_else(|error| panic!("{name} write failed: {error}"));
    }
    let long = "call_provider_identity_longer_than_forty_characters";
    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: long,
            path: "a.txt",
        },
        Script::Success,
        Script::ToolRead {
            call: long,
            path: "b.txt",
        },
        Script::Success,
        Script::Success,
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    bypass(address, &session);
    for text in ["read a.txt", "read b.txt", "now answer"] {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            &serde_json::json!({ "text": text }).to_string(),
        );
        permission_residuals::wait_session_idle(address, &session);
    }
    child.stop_after_witness(&root);
    drop(child);
    let bodies = locked(&provider.bodies).clone();
    process_fixture::cleanup(&root);
    assert_eq!(
        bodies.len(),
        5,
        "every turn, and each tool continuation, reaches the provider"
    );
    let last: serde_json::Value = serde_json::from_str(&bodies[4])
        .unwrap_or_else(|error| panic!("third turn's request is not JSON: {error}"));
    let first: serde_json::Value = serde_json::from_str(&bodies[1])
        .unwrap_or_else(|error| panic!("first continuation is not JSON: {error}"));
    let (first_calls, _) = exchanges(&first);
    assert_eq!(first_calls.len(), 1);
    assert!(first_calls[0].len() <= 40, "{first_calls:?}");
    let (calls, outputs) = exchanges(&last);
    assert_eq!(calls.len(), 2, "both earlier calls are replayed: {calls:?}");
    assert_ne!(calls[0], calls[1], "the replayed calls share an identity");
    for (call, file) in calls.iter().zip(["alpha contents", "beta contents"]) {
        let paired: Vec<_> = outputs.iter().filter(|(id, _)| id == call).collect();
        assert_eq!(
            paired.len(),
            1,
            "call {call} has no single output: {outputs:?}"
        );
        assert!(
            paired.iter().any(|(_, output)| output.contains(file)),
            "call {call} is paired with another call's output: {outputs:?}"
        );
    }
}

fn gemini_frame(parts: Vec<serde_json::Value>) -> Script {
    let frame = serde_json::json!({
        "candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]
    });
    Script::Raw(format!("data: {frame}\n\n"))
}

fn configure_gemini_and_compatible(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    compatible_cache::configure_openrouter(root, "model-compatible");
    let save = |path: &Path, data: &Value| fs::write(path, data.to_string());
    let config = root.join("grapt.jsonc");
    let mut settings: Value = serde_json::from_slice(&fs::read(&config)?)?;
    settings["provider"]["accounts"]
        .as_array_mut().ok_or("provider accounts absent")?.push(value!({
            "id":"google", "route":"route-google", "account":"account-google",
            "credential_version":"fixture-v1", "policy_version":"fixture-v1",
            "protocol_family":"google-gemini", "endpoint":"https://generativelanguage.googleapis.com/v1beta",
            "credential":"google.credential", "discovery":"google-account-models.json"
        }));
    save(&config, &settings)?;
    fs::write(root.join("google.credential"), "fixture-google-key")?;
    save(
        &root.join("google-account-models.json"),
        &value!({"models":[{
            "slug":"gemini-3-fixture","visibility":"list","context_window":128000,
            "supported_reasoning_levels":[]
        }]}),
    )?;
    let catalog = root.join("model-catalog.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&catalog)?)?;
    inventory["google"] = value!({"id":"google","name":"Google","npm":"@ai-sdk/google","models":{
        "gemini-3-fixture":{"id":"gemini-3-fixture","name":"Gemini fixture","family":"gemini",
            "tool_call":true,"modalities":{"input":["text"],"output":["text"]},
            "limit":{"context":128000,"output":8192}}
    }});
    save(&catalog, &inventory)?;
    Ok(())
}

fn select_model(address: SocketAddr, session: &str, provider: &str, model: &str) {
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{session}/model"),
        &value!({"model":{"providerID":provider,"id":model}}).to_string(),
    );
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
}

/// Gemini reads a file, the Session moves to a compatible model and back
/// across a restart. An `auto` lens moves with the model; a selected one stays.
#[test]
fn a_model_switch_moves_an_auto_lens_and_keeps_a_selected_one(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for selected in ["auto", "google"] {
        let root = root(&format!("lens-switch-{selected}"));
        let _cleanup = terminal_coordination::RootCleanup(root.clone());
        prepare(&root, 200_000);
        configure_gemini_and_compatible(&root)?;
        fs::write(root.join("first.txt"), "first read")?;
        let provider = ProviderFixture::start(vec![
            gemini_frame(vec![value!({
                "functionCall":{"id":"call_lens","name":"read_file","args":{"Path":"first.txt"}},
                "thoughtSignature":"fixture-lens-signature"
            })]),
            gemini_frame(vec![value!({"text":"read"})]),
            Script::CompatibleSuccess,
            gemini_frame(vec![value!({"text":"back"})]),
        ]);
        let lens = [("GRAPT_TOOL_LENS", selected)];
        let start = || process_fixture::spawn_with(&root, provider.address, &lens);
        let mut product = start();
        let mut address = await_ready(&root, &mut product);
        let session = create(address);
        bypass(address, &session);
        for (index, (vendor, model)) in [
            ("google", "gemini-3-fixture"),
            ("openrouter", "model-compatible"),
            ("google", "gemini-3-fixture"),
        ]
        .into_iter()
        .enumerate()
        {
            if index == 2 {
                product.stop_after_witness(&root);
                drop(product);
                product = start();
                address = await_ready(&root, &mut product);
            }
            select_model(address, &session, vendor, model);
            let id = format!("msg_lens_switch_{index}");
            let prompt = value!({"id":id,"text":format!("Continue task {index}")});
            let path = format!("/api/session/{session}/prompt");
            json(address, "POST", &path, &prompt.to_string());
            manual_compaction::assert_carried(&root, &id, "session.execution.succeeded.1");
            permission_residuals::wait_session_idle(address, &session);
        }
        let bodies = locked(&provider.bodies).clone();
        product.stop_after_witness(&root);
        assert_eq!(bodies.len(), 4);
        assert!(bodies.iter().all(|body| !body.contains("core/tool-lens")));
        // Under its own lens Gemini's signed call replays exactly as it was made.
        for body in [&bodies[1], &bodies[3]] {
            assert!(body.contains(r#""name":"read_file""#), "{body}");
            assert!(body.contains(r#""Path":"first.txt""#), "{body}");
            assert!(body.contains("fixture-lens-signature"), "{body}");
            assert!(!body.contains("[Historical tool"), "{body}");
        }
        let switched: Value = serde_json::from_str(&bodies[2])?;
        let offers =
            |name: &str| members(&switched["tools"]).any(|tool| tool["function"]["name"] == name);
        let calls = members(&switched["messages"])
            .flat_map(|message| members(&message["tool_calls"]))
            .count();
        let moved = selected == "auto";
        assert_eq!((offers("read"), offers("read_file")), (moved, !moved));
        assert_eq!(calls, usize::from(!moved));
        assert_eq!(
            bodies[2].contains("invoked `read_file` (canonical `read`)"),
            moved
        );
        assert!(bodies[2].contains("first read"), "{}", bodies[2]);
    }
    Ok(())
}

/// Gemini runs a tool, then its next request is refused: the fallback model of
/// another family finishes the same turn from the recorded result.
#[test]
fn a_fallback_to_another_family_finishes_a_turn_that_ran_a_tool(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("lens-fallback-midturn");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 200_000);
    configure_gemini_and_compatible(&root)?;
    let path = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    config["fallback_chain"] = value!([{"provider":"openrouter","model":"model-compatible"}]);
    fs::write(&path, config.to_string())?;
    fs::write(root.join("first.txt"), "first read")?;
    let provider = ProviderFixture::start(vec![
        gemini_frame(vec![value!({
            "functionCall":{"id":"call_lens","name":"read_file","args":{"Path":"first.txt"}}
        })]),
        Script::Refused {
            status: 503,
            body: "unavailable",
        },
        Script::CompatibleSuccess,
    ]);
    let mut product = spawn(&root, provider.address);
    let address = await_ready(&root, &mut product);
    let session = create(address);
    bypass(address, &session);
    select_model(address, &session, "google", "gemini-3-fixture");
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_lens_fallback","text":"read first.txt"}"#,
    );
    manual_compaction::assert_carried(&root, "msg_lens_fallback", "session.execution.succeeded.1");
    let bodies = locked(&provider.bodies).clone();
    product.stop_after_witness(&root);
    assert_eq!(bodies.len(), 3);
    let fallback: Value = serde_json::from_str(&bodies[2])?;
    // The new lens's guidance follows as a system update, never an answer.
    let last = members(&fallback["messages"])
        .filter(|message| message["role"] != "system")
        .last()
        .ok_or("messages")?;
    assert_eq!(last["role"], "user", "{last}");
    let record = last["content"].as_str().ok_or("record")?;
    assert!(record.contains("invoked `read_file`") && record.contains("first read"));
    Ok(())
}

#[test]
fn gemini_replays_renamed_signed_calls_and_switches_with_portable_ids(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("gemini-call-identities");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 200_000);
    configure_gemini_and_compatible(&root)?;
    fs::write(root.join("first.txt"), "first read")?;
    fs::write(root.join("second.txt"), "second read")?;
    let signed = |path: &str, signature: &str| {
        value!({
            "functionCall":{"id":"call_shared","name":"read","args":{"path":path}},
            "thoughtSignature":signature
        })
    };
    let provider = ProviderFixture::start(vec![
        gemini_frame(vec![signed("first.txt", "fixture-first-signature")]),
        gemini_frame(vec![value!({"text":"first complete"})]),
        gemini_frame(vec![
            signed("second.txt", "fixture-second-signature"),
            value!({"functionCall":{"name":"read","args":{"path":"first.txt"}},
                    "thoughtSignature":"fixture-synthetic-signature"}),
        ]),
        gemini_frame(vec![value!({"text":"second complete"})]),
        gemini_frame(vec![value!({"text":"history restored"})]),
        Script::CompatibleSuccess,
    ]);
    // One lens on both sides of the switch, so the calls replay as calls.
    let start =
        || process_fixture::spawn_with(&root, provider.address, &[process_fixture::CANONICAL_LENS]);
    let mut product = start();
    let mut address = await_ready(&root, &mut product);
    let session = create(address);
    bypass(address, &session);
    let select =
        |address, provider: &str, model: &str| select_model(address, &session, provider, model);
    let prompt_path = format!("/api/session/{session}/prompt");
    select(address, "google", "gemini-3-fixture");
    for index in 0..4 {
        if index == 2 {
            product.stop_after_witness(&root);
            drop(product);
            seed_stale_gemini_replay(&root, &session)?;
            product = start();
            address = await_ready(&root, &mut product);
        } else if index == 3 {
            select(address, "openrouter", "model-compatible");
        }
        let id = format!("msg_gemini_identity_{index}");
        let prompt = value!({"id":id,"text":format!("Continue task {index}")});
        json(address, "POST", &prompt_path, &prompt.to_string());
        manual_compaction::assert_carried(&root, &id, "session.execution.succeeded.1");
        permission_residuals::wait_session_idle(address, &session);
    }
    let bodies = locked(&provider.bodies);
    let switched = serde_json::from_str(&bodies[5])?;
    for body in &bodies[3..5] {
        assert_gemini_replay(&serde_json::from_str(body)?, &switched)?;
    }
    drop(bodies);
    product.stop_after_witness(&root);
    Ok(())
}

// The previous writer renamed the typed Tool item and retained the original
// ID in its adjacent signed Gemini artifact. Restore those durable bytes.
fn seed_stale_gemini_replay(root: &Path, session: &str) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
    use grapt_store::event::session_message::{
        decode_appended, encode_appended, ContentAppendedFact,
    };

    let db = rusqlite::Connection::open(root.join("database.sqlite3"))?;
    let (seq, data): (i64, String) = db.query_row(
        "SELECT state.seq, state.data FROM event AS state
         JOIN event AS tool ON state.seq = tool.seq + 1
         WHERE state.aggregate_id = ?1 AND tool.aggregate_id = state.aggregate_id
           AND state.type = 'session.content.appended.1' AND tool.type = state.type
           AND json_extract(state.data, '$.item.kind') = 'opaque'
           AND json_extract(tool.data, '$.item.call') GLOB 'call_shared_*'",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let content = decode_appended(&serde_json::from_str(&data)?)?;
    let artifacts = FilesystemArtifactStore::open(
        root.join("dogfood-artifacts"),
        b"secode-live-headless1-artifacts-v1".to_vec(),
        Box::new(SystemClock),
    )?;
    let payload = content.item().payload();
    let page = artifacts.fetch(
        payload,
        0,
        ReadBudget::new(payload.length()).ok_or("replay length")?,
    )?;
    let mut state: Value = serde_json::from_slice(page.bytes())?;
    assert_eq!(
        state["item"]["thoughtSignature"],
        "fixture-second-signature"
    );
    assert_ne!(state["item"]["functionCall"]["id"], "call_shared");
    state["item"]["functionCall"]["id"] = value!("call_shared");
    let bytes = serde_json::to_vec(&state)?;
    let bound = CaptureBound::new(4096, 4096).ok_or("capture bound")?;
    let captured = artifacts.capture(
        bytes.as_slice(),
        bound,
        ArtifactKind::CapturedOutput,
        Sensitivity::SecretBearing,
    )?;
    let item = grapt_types::NormalizedContentItem::new(
        content.item().ordinal(),
        grapt_types::ContentKind::Opaque,
        captured.reference().clone(),
    );
    let stale = encode_appended(&ContentAppendedFact::new(
        content.message().clone(),
        item,
        captured.disposition(),
    )?);
    assert_eq!(
        db.execute(
            "UPDATE event SET data = ?1 WHERE seq = ?2",
            rusqlite::params![stale.to_string(), seq]
        )?,
        1
    );
    Ok(())
}

fn assert_gemini_replay(
    resumed: &Value,
    switched: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let parts = members(&resumed["contents"])
        .flat_map(|message| members(&message["parts"]))
        .collect::<Vec<_>>();
    let mut ids = std::collections::BTreeSet::new();
    for signature in ["first", "second", "synthetic"] {
        let signature = format!("fixture-{signature}-signature");
        let call = parts
            .iter()
            .find(|part| part["thoughtSignature"] == signature)
            .and_then(|part| part["functionCall"]["id"].as_str())
            .ok_or("signed call absent")?;
        assert!(call.len() <= 40 && ids.insert(call), "{call}");
        assert!(
            parts
                .iter()
                .any(|part| part["functionResponse"]["id"] == call),
            "{call}"
        );
    }
    let messages = &switched["messages"];
    let calls = members(messages).flat_map(|msg| members(&msg["tool_calls"]));
    assert_eq!(
        calls
            .filter_map(|item| item["id"].as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        ids
    );
    let results = members(messages).filter_map(|msg| msg["tool_call_id"].as_str());
    assert_eq!(results.collect::<std::collections::BTreeSet<_>>(), ids);
    Ok(())
}

fn members(array: &Value) -> impl Iterator<Item = &Value> {
    array.as_array().into_iter().flatten()
}
