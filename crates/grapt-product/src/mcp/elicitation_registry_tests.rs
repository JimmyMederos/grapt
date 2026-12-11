//! The configured-call registry and durable form producer on one duplex connection.
use super::elicitation::FormProducer;
use crate::mcp;
use grapt_store::form::{catalog::FormState, global_catalog::pending_global_forms, FormService};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn server(stream: tokio::io::DuplexStream) -> Result<Option<Value>, String> {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    for expected in [
        "initialize",
        "notifications/initialized",
        "tools/list",
        "tools/call",
    ] {
        let mut line = String::new();
        tokio::io::AsyncReadExt::take(&mut read, 8192)
            .read_line(&mut line)
            .await
            .map_err(|error| error.to_string())?;
        let message: Value = serde_json::from_str(&line).map_err(|error| error.to_string())?;
        assert_eq!(message["method"], expected);
        let result = match expected {
            "initialize" => {
                json!({"protocolVersion":grapt_mcp::PROTOCOL_VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"greeter","version":"1"}})
            }
            "notifications/initialized" => continue,
            "tools/list" => json!({"tools":[{"name":"greet","inputSchema":{"type":"object"}}]}),
            "tools/call" => {
                let elicitation = json!({"jsonrpc":"2.0","id":"name-request","method":"elicitation/create","params":{"message":"Name?","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}});
                write
                    .write_all((elicitation.to_string() + "\n").as_bytes())
                    .await
                    .map_err(|error| error.to_string())?;
                line.clear();
                let count = tokio::io::AsyncReadExt::take(&mut read, 8192)
                    .read_line(&mut line)
                    .await
                    .map_err(|error| error.to_string())?;
                if count == 0 {
                    return Ok(None);
                }
                let reply: Value =
                    serde_json::from_str(&line).map_err(|error| error.to_string())?;
                assert_eq!(reply["id"], "name-request");
                let terminal = json!({"jsonrpc":"2.0","id":message["id"],"result":{"content":[{"type":"text","text":"greeted"}]}});
                write
                    .write_all((terminal.to_string() + "\n").as_bytes())
                    .await
                    .map_err(|error| error.to_string())?;
                return Ok(Some(reply));
            }
            _ => return Err("unexpected fixture phase".into()),
        };
        let reply = json!({"jsonrpc":"2.0","id":message["id"],"result":result});
        write
            .write_all((reply.to_string() + "\n").as_bytes())
            .await
            .map_err(|error| error.to_string())?;
    }
    Err("fixture never reached its tool call".into())
}

struct CallFixture {
    inbox: crate::application::test_gateway::TestGateway,
    _ui: (grapt_api::RunningApiHost, tokio::net::TcpStream),
    registry: Arc<mcp::McpRegistry>,
    server: tokio::task::JoinHandle<Result<Option<Value>, String>>,
    call: tokio::task::JoinHandle<Result<grapt_mcp::ToolCallOutcome, mcp::McpCallRefusal>>,
}

const DIRECTORY: &str = "/elicitation-registry";

async fn start_call(
    mut store: grapt_store::EventStore,
    call_timeout: Duration,
) -> Result<CallFixture, Box<dyn std::error::Error>> {
    FormService::initialize(&mut store)?;
    let inbox = crate::application::test_gateway::TestGateway::start(store)?;
    let producer = FormProducer {
        hooks: None,
        gateway: inbox.gateway(),
        ids: Arc::new(grapt_store::OsRandomIds::seed()?),
        clock: Arc::new(grapt_store::SystemClock),
        hub: crate::application::event_hub()?,
    };
    let _ui =
        crate::application::session_config::tests::ingress::form_approver(&producer.hub).await?;
    let registry = Arc::new(mcp::registry(std::sync::Arc::new(
        grapt_store::SystemClock,
    ))?);
    let (client, peer) = tokio::io::duplex(8192);
    let server = tokio::spawn(server(peer));
    let declaration = mcp::Declaration::Local {
        command: vec!["greeter".into()],
        cwd: DIRECTORY.into(),
        environment: BTreeMap::new(),
        timeouts: mcp::McpTimeouts::default(),
    };
    let incarnation = registry
        .install_live_for_test(DIRECTORY, "greeter", declaration.clone(), client, "greeter")
        .await;
    let approved = mcp::LaunchIdentity {
        declaration: std::sync::Arc::new(declaration),
        program: "greeter".into(),
        cwd: DIRECTORY.into(),
        arguments: Vec::new(),
        incarnation,
    };
    let mut forms = producer.connect(DIRECTORY, "greeter")?;
    let running_registry = Arc::clone(&registry);
    let tool = grapt_mcp::McpToolName::new("greet").ok_or("tool")?;
    let call = tokio::spawn(async move {
        running_registry
            .call_with(
                crate::mcp::ToolCall {
                    target: crate::mcp::CallTarget {
                        location: DIRECTORY,
                        server: "greeter",
                        tool: &tool,
                        approved: &approved,
                    },
                    call_id: "call-one",
                    arguments: json!({}),
                    deadline: call_timeout,
                    attempt: None,
                    metadata: None,
                },
                Some(&mut forms),
            )
            .await
    });
    Ok(CallFixture {
        inbox,
        _ui,
        registry,
        server,
        call,
    })
}

async fn pending_form(
    inbox: &crate::application::test_gateway::TestGateway,
) -> Result<grapt_store::form::global_catalog::GlobalFormRecord, Box<dyn std::error::Error>> {
    Ok(tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let rows = inbox
                .gateway()
                .exclusive(|inbox| {
                    pending_global_forms(inbox.store()).map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| error.to_string())??;
            if let Some(row) = rows.into_iter().next() {
                return Ok::<_, String>(row);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await??)
}

#[tokio::test]
async fn registry_call_consumes_the_form_reply_once_and_retirement_cannot_resume_it() -> TestResult
{
    for retire in [false, true] {
        let CallFixture {
            inbox,
            _ui,
            registry,
            server,
            call,
        } = start_call(
            grapt_store::EventStore::open_in_memory()?,
            Duration::from_secs(2),
        )
        .await?;
        let row = pending_form(&inbox).await?;
        if retire {
            registry
                .with_status(DIRECTORY, &BTreeMap::new(), |entries| {
                    assert!(entries.is_empty())
                })
                .await;
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), call).await??,
                Err(mcp::McpCallRefusal::ConnectionReplaced { .. })
            ));
            let event: grapt_types::EventId = "evt_late_answer".parse()?;
            let (id, binding) = (row.id.clone(), row.binding.clone());
            let state = inbox.on_writer(move |inbox| {
                let state = pending_global_forms(inbox.store())
                    .map_err(|error| error.to_string())?
                    .first()
                    .map(|form| form.state.clone());
                FormService::answer_global_on(
                    inbox.store_mut(),
                    &event,
                    &id,
                    &binding,
                    &json!({"name":"late"}),
                    2,
                )
                .map_err(|error| error.to_string())?;
                Ok::<_, String>(state)
            })??;
            assert_eq!(
                state,
                Some(FormState::Suspended(
                    grapt_types::FormSuspensionReason::Shutdown
                ))
            );
            assert!(tokio::time::timeout(Duration::from_secs(1), server)
                .await???
                .is_none());
        } else {
            let event: grapt_types::EventId = "evt_live_answer".parse()?;
            let (id, binding) = (row.id.clone(), row.binding.clone());
            inbox.on_writer(move |inbox| {
                FormService::answer_global_on(
                    inbox.store_mut(),
                    &event,
                    &id,
                    &binding,
                    &json!({"name":"fixture-name"}),
                    2,
                )
                .map_err(|error| error.to_string())
            })??;
            let outcome = call.await?.map_err(|error| format!("{error:?}"))?;
            assert_eq!(outcome.text(), "greeted");
            let response = server.await??.ok_or("server received no answer")?;
            assert_eq!(
                response["result"],
                json!({"action":"accept","content":{"name":"fixture-name"}})
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn committed_elicitation_answer_reaches_the_caller_while_all_readers_are_held() -> TestResult
{
    use crate::application::test_readers::HeldReaders;
    use grapt_store::read_pool::READ_WAIT;

    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("forms.sqlite3"), "form-pressure")?;
    let held = HeldReaders::new(store.read_pool()?.ok_or("reader pool")?)?;
    let CallFixture {
        inbox,
        _ui,
        registry: _registry,
        server,
        call,
    } = start_call(store, Duration::from_secs(2)).await?;
    let row = pending_form(&inbox).await?;
    let event: grapt_types::EventId = "evt_reader_pressure_answer".parse()?;
    let (id, binding) = (row.id.clone(), row.binding.clone());
    assert_eq!(
        inbox.on_writer(move |inbox| {
            FormService::answer_global_on(
                inbox.store_mut(),
                &event,
                &id,
                &binding,
                &json!({"name":"fixture-name"}),
                2,
            )
            .map_err(|error| error.to_string())
        })??,
        grapt_types::CasOutcome::Applied
    );
    let outcome = tokio::time::timeout(READ_WAIT + Duration::from_secs(2), call)
        .await??
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(outcome.text(), "greeted");
    let reply = server.await??.ok_or("MCP server received no answer")?;
    assert_eq!(
        reply["result"],
        json!({"action":"accept","content":{"name":"fixture-name"}})
    );
    drop(held);
    Ok(())
}
