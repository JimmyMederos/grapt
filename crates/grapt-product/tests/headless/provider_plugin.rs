//! Declared and withheld plugin generations at the ordinary provider boundary.
use super::*;

fn write_echo_plugin(path: &Path) {
    fs::write(
        path,
        r#"export default {
  id: "cpk.fixture.echo",
  async setup(ctx) {
    await ctx.tool.hook("execute.after", (event) => {
      if (event.status === "error" && event.tool === "cpk_fixture_echo")
        event.error.message += " (after hook)"
    })
    await ctx.tool.transform((draft) => draft.add({
      name: "cpk_fixture_echo",
      description: "Fixture echo",
      args: {type:"object",additionalProperties:false,properties:{text:{type:"string"}},required:["text"]},
      async execute(input) {
        if (input.text === "refuse") throw new Error("fixture refused")
        return {title:"cpk witness",output:`cpk:${input.text}`,metadata:{}}
      }
    }))
    await ctx.integration.transform(draft => {
      draft.list().push({id:"fixture",name:"Fixture",methods:[],connections:[]})
      draft.method.update({
        integrationID:"fixture", method:{id:"oauth",type:"oauth",label:"Fixture login"},
        authorize() { return {mode:"auto",callback(){return {}}} },
      })
    })
  }
}
"#,
    )
    .unwrap_or_else(|error| panic!("plugin fixture write failed: {error}"));
}

fn declaration(root: &Path) -> PathBuf {
    let plugin = root.join("echo-plugin").join("echo.mjs");
    fs::create_dir_all(plugin.parent().unwrap_or(root))
        .unwrap_or_else(|error| panic!("plugin directory: {error}"));
    write_echo_plugin(&plugin);
    let config = root.join("declared-plugin.jsonc");
    fs::write(
        &config,
        serde_json::json!({"plugins":[{"package":plugin}]}).to_string(),
    )
    .unwrap_or_else(|error| panic!("plugin configuration: {error}"));
    config
}

#[test]
fn provider_calls_a_declared_plugin_tool() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("provider-plugin");
    prepare(&root, 120_000);
    fs::create_dir_all(root.join("global-config"))?;
    fs::write(
        root.join("global-config/grapt.json"),
        r#"{"permission":{"cpk_fixture_echo":"allow"}}"#,
    )?;
    let config = declaration(&root);
    let environment = plugin_tool::plugin_environment(&root, &plugin_tool::node(), &config);
    let pairs = environment
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_echo",
            tool: "cpk_fixture_echo",
            arguments: serde_json::json!({"text":"fixture"}),
        },
        Script::ToolInput {
            call: "call_refused",
            tool: "cpk_fixture_echo",
            arguments: serde_json::json!({"text":"refuse"}),
        },
        Script::Success,
    ]);
    let mut child = spawn_with(&root, provider.address, &pairs);
    let address = await_ready(&root, &mut child);
    json(address, "GET", "/api/plugin", "");
    for index in 0..130 {
        let integrations = json(address, "GET", "/api/integration", "");
        assert!(
            integrations["data"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|row| row["id"] == "fixture" && row["methods"][0]["id"] == "oauth")),
            "integration projection lost the plugin method at read {index}"
        );
    }
    let session = json(address, "POST", "/api/session", "{}")["data"]["id"]
        .as_str()
        .ok_or("session absent")?
        .to_owned();
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Call the fixture echo tool."}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    let history = json(
        address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    assert!(
        history["data"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(|message| message["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "tool"
                    && part["name"] == "cpk_fixture_echo"
                    && part["state"]["status"] == "completed")))),
        "plugin call did not complete: {history}"
    );
    let refused = history["data"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|part| part["id"] == "call_refused")
        .ok_or("plugin refusal did not settle")?;
    assert_eq!(refused["state"]["status"], "error");
    child.stop_after_witness(&root);
    assert_refusal_artifact(&root, &session)?;
    process_fixture::cleanup(&root);
    Ok(())
}

fn assert_refusal_artifact(root: &Path, session: &str) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::{ToolFailureReason, ToolTerminalOutcome};

    let database = rusqlite::Connection::open_with_flags(
        root.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let data: String = database.query_row(
        "SELECT data FROM event WHERE aggregate_id = ?1 AND type = 'session.tool.terminal.1'
         AND json_extract(data, '$.outcome.kind') = 'failed'",
        [session],
        |row| row.get(0),
    )?;
    let terminal =
        grapt_store::event::session_tool_terminal::decode(&serde_json::from_str(&data)?)?;
    let ToolTerminalOutcome::Failed {
        reason: ToolFailureReason::EffectFailed,
        detail: Some(detail),
    } = terminal.outcome()
    else {
        return Err("plugin refusal lacks its failure detail".into());
    };
    assert!(detail.disposition().is_complete());
    let artifacts = FilesystemArtifactStore::open(
        root.join("dogfood-artifacts"),
        b"secode-live-headless1-artifacts-v1".to_vec(),
        Box::new(SystemClock),
    )?;
    let page = artifacts.fetch(
        detail.reference(),
        0,
        ReadBudget::new(1024).ok_or("read bound")?,
    )?;
    assert_eq!(
        page.bytes(),
        b"plugin invocation failed: fixture refused (after hook)"
    );
    Ok(())
}

#[test]
fn provider_completes_with_a_withheld_plugin_generation() {
    let _journey = process_journey_custody();
    let root = root("provider-plugin-withheld");
    prepare(&root, 120_000);
    let config = declaration(&root);
    let pairs = [(
        "GRAPT_CONFIG",
        config
            .to_str()
            .unwrap_or_else(|| panic!("configuration path is not UTF-8")),
    )];
    let provider = ProviderFixture::start(vec![Script::Success]);
    let mut child = spawn_with(&root, provider.address, &pairs);
    let address = await_ready(&root, &mut child);
    let (status, plugins) = request(address, "GET", "/api/plugin", "");
    assert_eq!(status, 400, "an unconfigured plugin runtime was admitted");
    assert!(
        String::from_utf8_lossy(&plugins).contains("packaged plugin-runtime/runtime.json"),
        "unavailable runtime refusal omitted its cause"
    );
    assert!(!root.join("plugin-runtime").exists());
    let session = json(address, "POST", "/api/session", "{}")["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("session absent"))
        .to_owned();
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Hello"}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
}

/// Opens an event subscription inside the first Session's call and keeps it;
/// the next call, from another Session, tries to read through it.
const EVENT_PROBE: &str = r#"let held
const settle = (promise) => Promise.race([
  promise.then((item) => item.done ? "closed" : "event", (error) => `refused:${error}`),
  new Promise((resolve) => setTimeout(() => resolve("timed out"), 3000)),
])
export default { id: "cpk.fixture.events", async setup(ctx) {
  await ctx.tool.transform((draft) => draft.add({
    name: "cpk_event_probe", description: "Event probe", args: {type:"object"},
    async execute() {
      if (held === undefined) {
        held = ctx.event.subscribe()
        const titleChanged = async () => {
          for (;;) {
            const item = await held.next()
            if (item.done || item.value?.type === "session.title.changed") return item
          }
        }
        return {title:"opened", output:`opened:${await settle(titleChanged())}`, metadata:{}}
      }
      return {title:"probe", output:await settle(held.next()), metadata:{}}
    },
  }))
} }
"#;

#[test]
fn a_plugin_event_subscription_never_reads_through_another_session(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("provider-plugin-events");
    prepare(&root, 120_000);
    fs::create_dir_all(root.join("global-config"))?;
    fs::write(
        root.join("global-config/grapt.json"),
        r#"{"permission":{"cpk_event_probe":"allow"}}"#,
    )?;
    let plugin = root.join("event-plugin").join("events.mjs");
    fs::create_dir_all(plugin.parent().ok_or("plugin parent")?)?;
    fs::write(&plugin, EVENT_PROBE)?;
    let config = root.join("declared-plugin.jsonc");
    fs::write(
        &config,
        serde_json::json!({"plugins":[{"package":plugin}]}).to_string(),
    )?;
    let environment = plugin_tool::plugin_environment(&root, &plugin_tool::node(), &config);
    let pairs = environment
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    let probe = |call| Script::ToolInput {
        call,
        tool: "cpk_event_probe",
        arguments: serde_json::json!({}),
    };
    let provider = ProviderFixture::start(vec![
        probe("call_owner"),
        Script::Success,
        probe("call_other"),
        Script::Success,
    ]);
    let mut child = spawn_with(&root, provider.address, &pairs);
    let address = await_ready(&root, &mut child);
    for role in ["owner", "other"] {
        let session = json(address, "POST", "/api/session", "{}")["data"]["id"]
            .as_str()
            .ok_or("session absent")?
            .to_owned();
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"text":"Call the event probe."}"#,
        );
        if role == "owner" {
            // Rename through the published route while the plugin waits. Each
            // distinct title emits a Session event without queuing another turn.
            let mut rename = 0;
            let returned = permission_residuals::wait_until(
                Duration::from_secs(15),
                Duration::from_millis(100),
                || {
                    if provider.calls.load(Ordering::SeqCst) >= 2 {
                        return true;
                    }
                    rename += 1;
                    let (status, _) = request(
                        address,
                        "POST",
                        &format!("/api/session/{session}/rename"),
                        &serde_json::json!({"title":format!("Owner event {rename}")}).to_string(),
                    );
                    assert_eq!(status, 204);
                    false
                },
            );
            assert!(returned.is_some(), "the owner did not return a tool result");
        }
        permission_residuals::wait_session_idle(address, &session);
    }
    let owner = permission_boundaries::output(&provider, "call_owner");
    assert!(
        owner_received_an_event(&owner)?,
        "the owning Session could not read its own subscription: {owner}"
    );
    let other = permission_boundaries::output(&provider, "call_other");
    assert!(
        other.contains("refused:") && other.contains("belongs to another plugin"),
        "a second Session read through the first Session's subscription: {other}"
    );
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}

fn owner_received_an_event(output: &str) -> Result<bool, serde_json::Error> {
    let result: serde_json::Value = serde_json::from_str(output)?;
    Ok(result["output"] == "opened:event")
}

#[test]
fn a_timed_out_plugin_event_owner_is_rejected() -> Result<(), serde_json::Error> {
    assert!(!owner_received_an_event(
        r#"{"output":"opened:timed out"}"#
    )?);
    Ok(())
}

/// A plugin that exits after one call, and a sibling that counts its calls
/// inside one process: a restarted sibling would count from one again.
const CRASHER: &str = r#"export default { id: "cpk.fixture.crasher", async setup(ctx) {
  await ctx.tool.transform((draft) => draft.add({ name: "cpk_crash", description: "Crash", args: {type:"object"},
    async execute() { setTimeout(() => process.exit(3), 20); return {title:"crash", output:"exiting", metadata:{}} } }))
} }
"#;
const COUNTER: &str = r#"let calls = 0
export default { id: "cpk.fixture.counter", async setup(ctx) {
  await ctx.tool.transform((draft) => draft.add({ name: "cpk_count", description: "Count", args: {type:"object"},
    async execute() { calls += 1; return {title:"count", output:`count:${calls}`, metadata:{}} } }))
} }
"#;

#[test]
fn one_plugin_exiting_never_restarts_its_healthy_sibling_on_refresh(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("provider-plugin-continuity");
    prepare(&root, 120_000);
    fs::create_dir_all(root.join("global-config"))?;
    fs::write(
        root.join("global-config/grapt.json"),
        r#"{"permission":{"cpk_crash":"allow","cpk_count":"allow"}}"#,
    )?;
    let mut packages = Vec::new();
    for (name, source) in [("crasher", CRASHER), ("counter", COUNTER)] {
        let plugin = root.join(name).join("plugin.mjs");
        fs::create_dir_all(plugin.parent().ok_or("plugin parent")?)?;
        fs::write(&plugin, source)?;
        packages.push(serde_json::json!({"package":plugin}));
    }
    let config = root.join("declared-plugin.jsonc");
    fs::write(&config, serde_json::json!({"plugins":packages}).to_string())?;
    let environment = plugin_tool::plugin_environment(&root, &plugin_tool::node(), &config);
    let pairs = environment
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    let tool = |call, tool| Script::ToolInput {
        call,
        tool,
        arguments: serde_json::json!({}),
    };
    let provider = ProviderFixture::start(vec![
        tool("call_count_first", "cpk_count"),
        Script::Success,
        tool("call_crash", "cpk_crash"),
        Script::Success,
        tool("call_count_second", "cpk_count"),
        Script::Success,
    ]);
    let mut child = spawn_with(&root, provider.address, &pairs);
    let address = await_ready(&root, &mut child);
    let session = json(address, "POST", "/api/session", "{}")["data"]["id"]
        .as_str()
        .ok_or("session absent")?
        .to_owned();
    for _ in 0..3 {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"text":"Call the next fixture tool."}"#,
        );
        permission_residuals::wait_session_idle(address, &session);
        // Each listing refreshes the published plugin generation.
        thread::sleep(Duration::from_millis(200));
        json(address, "GET", "/api/plugin", "");
    }
    assert!(permission_boundaries::output(&provider, "call_crash").contains("exiting"));
    let second = permission_boundaries::output(&provider, "call_count_second");
    assert!(
        second.contains("count:2"),
        "a sibling's exit restarted the healthy counter plugin: {second}"
    );
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn pinned_stateengine_never_dispatches_to_a_replacement_plugin(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("peer-dispatch");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../grapt-mcp/tests/support/mcp-producer-version-peer.py");
    fs::write(root.join("generation"), "atlas")?;
    fs::create_dir_all(root.join("global-config"))?;
    fs::write(root.join("global-config/grapt.json"), serde_json::json!({
        "permission":{"stateengine_atlas":"allow"},
        "mcp":{"servers":{"stateengine":{"type":"local","command":["python3",script,root],"codemode":false}}}
    }).to_string())?;
    let config = declaration(&root);
    let plugin = root.join("echo-plugin/echo.mjs");
    fs::write(
        &plugin,
        fs::read_to_string(&plugin)?.replace("cpk_fixture_echo", "stateengine_atlas"),
    )?;
    let environment = plugin_tool::plugin_environment(&root, &plugin_tool::node(), &config);
    let pairs = environment
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect::<Vec<_>>();
    let probe = |call, text| Script::ToolInput {
        call,
        tool: "stateengine_atlas",
        arguments: serde_json::json!({"text":text}),
    };
    let provider = ProviderFixture::start(vec![
        Script::Success,
        probe("call_pinned", "blocked"),
        Script::Success,
        probe("call_fresh", "live"),
        Script::Success,
    ]);
    let mut child = spawn_with(&root, provider.address, &pairs);
    let address = await_ready(&root, &mut child);
    let turn = |session: &str| {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"text":"inspect","delivery":"queue","resume":true}"#,
        );
        permission_residuals::wait_session_idle(address, session);
    };
    let session = create(address);
    turn(&session);
    fs::write(root.join("generation"), "empty")?;
    let (status, body) = request(address, "POST", "/api/mcp/stateengine/reconnect", "");
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
    turn(&session);
    turn(&create(address));
    child.stop_after_witness(&root);
    let bodies = locked(&provider.bodies);
    assert_eq!(bodies.len(), 5);
    assert!(bodies[0].contains("Pinned navigation") && bodies[1].contains("Pinned navigation"));
    assert!(bodies[2].contains("stateengine_atlas is unavailable"));
    assert!(!bodies[2].contains("cpk:blocked"));
    assert!(bodies[4].contains("cpk:live"));
    Ok(())
}
