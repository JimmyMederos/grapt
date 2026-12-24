//! The configured-call registry and durable form producer on one duplex connection.
use super::elicitation::FormProducer;
use crate::runtime as mcp;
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
                json!({"protocolVersion":crate::PROTOCOL_VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"greeter","version":"1"}})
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

/// The live inbox gateway the producer writes its forms through.
struct Inbox(grapt_session::inbox::InboxGatewayOwner);

impl Inbox {
    fn gateway(&self) -> grapt_session::inbox::InboxGateway {
        self.0.handle()
    }

    fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> R + Send + 'static,
    ) -> Result<R, String> {
        self.gateway()
            .exclusive_blocking(work)
            .map_err(|error| error.to_string())
    }

    fn pending(&self) -> Result<Vec<grapt_store::form::global_catalog::GlobalFormRecord>, String> {
        self.on_writer(|i| pending_global_forms(i.store()).map_err(|e| e.to_string()))?
    }

    fn settle(
        &self,
        row: &grapt_store::form::global_catalog::GlobalFormRecord,
        event: &str,
        answer: Option<Value>,
    ) -> Result<grapt_types::CasOutcome, Box<dyn std::error::Error>> {
        let (ev, id, b) = (event.parse()?, row.id.clone(), row.binding.clone());
        Ok(self.on_writer(move |i| {
            match answer {
                Some(v) => FormService::answer_global_on(i.store_mut(), &ev, &id, &b, &v, 2),
                None => FormService::cancel_global_on(i.store_mut(), &ev, &id, &b, 2),
            }
            .map_err(|e| e.to_string())
        })??)
    }
}

struct CallFixture {
    inbox: Inbox,
    _sink: Arc<crate::runtime::sink::recording::RecordingSink>,
    registry: Arc<mcp::McpRegistry>,
    server: tokio::task::JoinHandle<Result<Option<Value>, String>>,
    call: tokio::task::JoinHandle<Result<crate::ToolCallOutcome, mcp::McpCallRefusal>>,
}

const DIRECTORY: &str = "/elicitation-registry";

async fn start_call(
    store: grapt_store::EventStore,
    call_timeout: Duration,
) -> Result<CallFixture, Box<dyn std::error::Error>> {
    let (inbox, sink, producer) = init_producer(store, true)?;
    let registry = Arc::new(mcp::registry(std::sync::Arc::new(
        grapt_store::SystemClock,
    ))?);
    let (client, peer) = tokio::io::duplex(8192);
    let server = tokio::spawn(server(peer));
    let approved = install_greeter(&registry, client).await;
    let mut forms = producer.connect(DIRECTORY, "greeter")?;
    let running_registry = Arc::clone(&registry);
    let call = tokio::spawn(async move {
        url_call(
            &running_registry,
            &approved,
            "call-one",
            call_timeout,
            Some(&mut forms),
        )
        .await
    });
    Ok(CallFixture {
        inbox,
        _sink: sink,
        registry,
        server,
        call,
    })
}

async fn pending_form(
    inbox: &Inbox,
) -> Result<grapt_store::form::global_catalog::GlobalFormRecord, Box<dyn std::error::Error>> {
    Ok(tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(row) = inbox.pending()?.into_iter().next() {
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
            _sink,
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
            inbox.settle(
                &row,
                "evt_live_answer",
                Some(json!({"name":"fixture-name"})),
            )?;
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
    use grapt_store::read_pool::READ_WAIT;

    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("forms.sqlite3"), "form-pressure")?;
    let held = HeldReaders::new(store.read_pool()?.ok_or("reader pool")?)?;
    let CallFixture {
        inbox,
        _sink,
        registry: _registry,
        server,
        call,
    } = start_call(store, Duration::from_secs(2)).await?;
    let row = pending_form(&inbox).await?;
    assert_eq!(
        inbox.settle(
            &row,
            "evt_reader_pressure_answer",
            Some(json!({"name":"fixture-name"}))
        )?,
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

/// Every reader of a file-backed pool, held on its own synchronous worker
/// until dropped.
struct HeldReaders {
    release: Option<std::sync::mpsc::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl HeldReaders {
    fn new(pool: grapt_store::read_pool::ReadPool) -> Result<Self, String> {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (ready, readiness) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let mut held = Vec::new();
            while let Ok(reader) = pool.checkout() {
                held.push(reader);
            }
            let saturated = !held.is_empty()
                && matches!(
                    pool.checkout(),
                    Err(grapt_store::read_pool::ReadPoolError::Busy)
                );
            let _ = ready.send(saturated);
            let _ = released.recv();
            drop(held);
        });
        let held = Self {
            release: Some(release),
            worker: Some(worker),
        };
        match readiness.recv_timeout(grapt_store::read_pool::READ_WAIT * 3 + Duration::from_secs(5))
        {
            Ok(true) => Ok(held),
            Ok(false) => Err("reader saturation was not bounded".into()),
            Err(error) => Err(error.to_string()),
        }
    }
}

impl Drop for HeldReaders {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(worker) = self.worker.take() {
            assert!(worker.join().is_ok(), "reader holder panicked");
        }
    }
}

const TWO_URLS: &str = r#"{"jsonrpc":"2.0","error":{"code":-32042,"message":"SENSITIVE_MSG","data":{"elicitations":[{"mode":"url","message":"Connect 1","url":"https://example.test/1?secret=TOP_SECRET_1","elicitationId":"ext-1"},{"mode":"url","message":"Connect 2","url":"https://example.test/2?secret=TOP_SECRET_2","elicitationId":"ext-2"}]}}}"#;
const BAD_URL: &str = r#"{"jsonrpc":"2.0","error":{"code":-32042,"message":"SENSITIVE_MSG","data":{"elicitations":[{"mode":"url","message":"Bad","url":"javascript:alert('TOP_SECRET_1')","elicitationId":"ext-1"}]}}}"#;
const OK_RETRY: &str =
    r#"{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"ok-retry"}]}}"#;
const T5: Duration = Duration::from_secs(5);
const V: &str = crate::PROTOCOL_VERSION;

type Sink = Arc<crate::runtime::sink::recording::RecordingSink>;
type AnyErr = Box<dyn std::error::Error + Send + Sync>;

fn init_producer(
    mut store: grapt_store::EventStore,
    attached: bool,
) -> Result<(Inbox, Sink, FormProducer), Box<dyn std::error::Error>> {
    FormService::initialize(&mut store)?;
    let inbox = Inbox(grapt_session::inbox::InboxGatewayOwner::start(
        store,
        Default::default(),
    )?);
    let sink = crate::runtime::sink::recording::RecordingSink::new();
    sink.attach(attached);
    let gateway = inbox.gateway();
    let ids = Arc::new(grapt_store::OsRandomIds::seed()?);
    let clock = Arc::new(grapt_store::SystemClock);
    let prod: FormProducer = FormProducer {
        gateway,
        ids,
        clock,
        events: sink.clone(),
    };
    Ok((inbox, sink, prod))
}

async fn install_greeter(
    reg: &mcp::McpRegistry,
    client: tokio::io::DuplexStream,
) -> mcp::LaunchIdentity {
    let decl = mcp::Declaration::Local {
        command: vec!["greeter".into()],
        cwd: DIRECTORY.into(),
        environment: BTreeMap::new(),
        timeouts: Default::default(),
    };
    let incarnation = reg
        .install_live_for_test(DIRECTORY, "greeter", decl.clone(), client, "greeter")
        .await;
    mcp::LaunchIdentity {
        declaration: Arc::new(decl),
        program: "greeter".into(),
        cwd: DIRECTORY.into(),
        arguments: vec![],
        incarnation,
    }
}

fn assert_redacted(text: &str) {
    const S: [&str; 6] = [
        "TOP_SECRET_1",
        "TOP_SECRET_2",
        "SENSITIVE_MSG",
        "ext-1",
        "ext-2",
        "example.test",
    ];
    assert!(S.iter().all(|s| !text.contains(s)), "leaked in {text:?}");
}

struct UrlRig {
    inbox: Inbox,
    _sink: Sink,
    producer: FormProducer,
    reg: Arc<mcp::McpRegistry>,
    app: mcp::LaunchIdentity,
    srv: tokio::task::JoinHandle<Result<usize, AnyErr>>,
}

async fn url_setup(
    proto: &'static str,
    attached: bool,
    replies: Vec<&'static str>,
) -> Result<UrlRig, Box<dyn std::error::Error>> {
    let (inbox, _sink, producer) =
        init_producer(grapt_store::EventStore::open_in_memory()?, attached)?;
    let reg = Arc::new(mcp::registry(Arc::new(grapt_store::SystemClock))?);
    let (client, peer) = tokio::io::duplex(8192);
    let srv = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(peer);
        let (mut r, mut line) = (BufReader::new(r), String::new());
        for step in [0, 1, 2] {
            line.clear();
            r.read_line(&mut line).await?;
            if step == 1 {
                continue;
            }
            let id = &serde_json::from_str::<Value>(&line)?["id"];
            let out = if step == 0 {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"{proto}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"greeter","version":"1"}}}}}}"#
                )
            } else {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[{{"name":"greet","inputSchema":{{"type":"object"}}}}]}}}}"#
                )
            };
            w.write_all(format!("{out}\n").as_bytes()).await?;
        }
        let mut calls = 0usize;
        for raw in replies {
            line.clear();
            if r.read_line(&mut line).await? == 0 {
                break;
            }
            calls += 1;
            let mut reply: Value = serde_json::from_str(raw)?;
            reply["id"] = serde_json::from_str::<Value>(&line)?["id"].clone();
            w.write_all(format!("{reply}\n").as_bytes()).await?;
        }
        Ok::<_, AnyErr>(calls)
    });
    let app = install_greeter(&reg, client).await;
    Ok(UrlRig {
        inbox,
        _sink,
        producer,
        reg,
        app,
        srv,
    })
}

async fn url_call(
    reg: &mcp::McpRegistry,
    approved: &mcp::LaunchIdentity,
    call_id: &str,
    deadline: Duration,
    h: Option<&mut dyn crate::host::channel::ServerRequestHandler>,
) -> Result<crate::ToolCallOutcome, mcp::McpCallRefusal> {
    let tool = crate::McpToolName::new("greet")
        .ok_or_else(|| mcp::McpCallRefusal::Protocol("tool".into()))?;
    let target = mcp::CallTarget {
        location: DIRECTORY,
        server: "greeter",
        tool: &tool,
        approved,
    };
    reg.call_with(
        mcp::ToolCall {
            target,
            call_id,
            arguments: json!({}),
            deadline,
            attempt: None,
            metadata: None,
        },
        h,
    )
    .await
}

type RefusalCase = (
    &'static str,
    bool,
    bool,
    &'static str,
    Option<Option<&'static str>>,
    Option<crate::elicitation::UrlElicitationOutcome>,
);

async fn check_refusal(
    (proto, attached, with_h, raw, settle, expected): RefusalCase,
) -> TestResult {
    let fx = url_setup(proto, attached, vec![raw]).await?;
    let mut forms = fx.producer.connect(DIRECTORY, "greeter")?;
    let refusal = if let Some(dec) = settle {
        let (r2, a2) = (Arc::clone(&fx.reg), fx.app.clone());
        let call = tokio::spawn(async move { url_call(&r2, &a2, "c", T5, Some(&mut forms)).await });
        fx.inbox.settle(
            &pending_form(&fx.inbox).await?,
            "evt_c",
            dec.map(|v| json!({"decision":v})),
        )?;
        call.await?.err().ok_or("expected refusal")?
    } else {
        let h = with_h.then_some(&mut forms as &mut dyn crate::host::channel::ServerRequestHandler);
        url_call(&fx.reg, &fx.app, "c", T5, h)
            .await
            .err()
            .ok_or("expected refusal")?
    };
    assert_redacted(&format!("{refusal:?}"));
    match expected {
        Some(o) => assert_eq!(refusal, mcp::McpCallRefusal::UrlElicitationRequired(o)),
        None => assert!(
            matches!(&refusal, mcp::McpCallRefusal::Protocol(d) if d.contains("unusable instructions"))
        ),
    }
    assert!(fx.inbox.pending()?.is_empty());
    assert_eq!(fx.srv.await?.map_err(|e| e.to_string())?, 1);
    Ok(())
}

#[tokio::test]
async fn url_elicitation_required_surfaces_live_forms_and_fails_closed() -> TestResult {
    use crate::elicitation::UrlElicitationOutcome as O;

    let fx = url_setup(V, true, vec![TWO_URLS, OK_RETRY]).await?;
    let (mut forms, r2, a2) = (
        fx.producer.connect(DIRECTORY, "greeter")?,
        Arc::clone(&fx.reg),
        fx.app.clone(),
    );
    let call =
        tokio::spawn(async move { url_call(&r2, &a2, "call-accept", T5, Some(&mut forms)).await });
    for (step, id, secret) in [(1, "ext-1", "TOP_SECRET_1"), (2, "ext-2", "TOP_SECRET_2")] {
        let row = pending_form(&fx.inbox).await?;
        let m = &row.info["metadata"];
        assert_eq!(
            (&m["kind"], &m["elicitationId"]),
            (&json!("mcp-url-elicitation"), &json!(id))
        );
        assert_ne!(row.binding.elicitation.as_str(), id);
        assert_eq!(
            row.binding.call.as_ref().map(|d| d.call.as_str()),
            Some("call-accept")
        );
        assert!(m["url"].as_str().is_some_and(|u| u.contains(secret)));
        fx.inbox.settle(
            &row,
            &format!("evt_a_{step}"),
            Some(json!({"decision":"accept"})),
        )?;
    }
    let refusal = call.await?.err().ok_or("expected Accepted")?;
    assert_eq!(
        refusal,
        mcp::McpCallRefusal::UrlElicitationRequired(O::Accepted)
    );
    assert_redacted(&format!("{refusal:?} {}", O::Accepted));
    let mut f2 = fx.producer.connect(DIRECTORY, "greeter")?;
    let retry = url_call(&fx.reg, &fx.app, "call-retry", T5, Some(&mut f2)).await;
    assert_eq!(retry.map_err(|e| format!("{e:?}"))?.text(), "ok-retry");
    assert_eq!(fx.srv.await?.map_err(|e| e.to_string())?, 2);

    let dec = Some(Some("decline"));
    let old = "2025-06-18";
    check_refusal((V, true, true, TWO_URLS, dec, Some(O::Declined))).await?;
    check_refusal((V, true, true, TWO_URLS, Some(None), Some(O::Cancelled))).await?;
    check_refusal((V, false, true, TWO_URLS, None, Some(O::NoRecipient))).await?;
    check_refusal((V, false, false, TWO_URLS, None, Some(O::NoRecipient))).await?;
    check_refusal((old, true, true, TWO_URLS, None, Some(O::NotNegotiated))).await?;
    check_refusal((V, true, true, BAD_URL, None, None)).await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn startup_url_elicitation_required_surfaces_startup_form_and_expires_cleanly() -> TestResult
{
    let bounds = crate::McpBounds::conservative()?;
    // Cases: (negotiate_2025, expire, want_substring, expect_suspended_form)
    for (negotiate, expire, want) in [
        (true, false, "manual retry required"),
        (true, true, "timed out"),
        (false, false, "not negotiated"),
    ] {
        let (inbox, _s, producer) =
            init_producer(grapt_store::EventStore::open_in_memory()?, true)?;
        let (client, peer) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(client);
        let (mut ch, mut sess) = (
            mcp::McpChannel::new(r, w, bounds),
            crate::session::McpSession::declared(crate::session::SessionBounds::conservative()?),
        );
        let mut forms = producer.connect_startup(mcp::Place {
            key: "/startup-url",
            directory: "/startup-url",
            server: "consent",
        })?;
        let peer_task = async {
            let (sr, mut sw) = tokio::io::split(peer);
            let (mut sr, mut line) = (BufReader::new(sr), String::new());
            sr.read_line(&mut line).await?;
            let id = &serde_json::from_str::<Value>(&line)?["id"];
            let mut err: Value = serde_json::from_str(TWO_URLS)?;
            if negotiate {
                let ok = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"2025-11-25","serverInfo":{{"name":"consent"}},"capabilities":{{}}}}}}"#
                );
                sw.write_all(format!("{ok}\n").as_bytes()).await?;
                for _ in 0..2 {
                    line.clear();
                    sr.read_line(&mut line).await?;
                }
                err["id"] = serde_json::from_str::<Value>(&line)?["id"].clone();
            } else {
                err["id"] = id.clone();
            }
            sw.write_all(format!("{err}\n").as_bytes()).await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let settle = async {
            for step in 1..=usize::from(negotiate && !expire) * 2 {
                let row = pending_form(&inbox).await?;
                assert_eq!(row.info["metadata"]["startup"], true);
                let ev = format!("evt_st_{step}");
                inbox.settle(&row, &ev, Some(json!({"decision":"accept"})))?;
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let run = super::startup::start_with(
            &mut ch,
            &mut sess,
            bounds,
            T5,
            T5,
            "test",
            Some(&mut forms),
        );
        let (started, p, s) = tokio::join!(run, peer_task, settle);
        p?;
        s?;
        let crate::session::Unusable::Failed(detail) =
            started.err().ok_or("expected failure")?.reason
        else {
            return Err("Failed".into());
        };
        assert!(detail.contains(want), "want {want:?} in {detail:?}");
        assert_redacted(&detail);
        let rows = inbox.pending()?;
        if expire {
            assert_eq!(rows.len(), 1);
            assert!(matches!(
                rows[0].state,
                FormState::Suspended(grapt_types::FormSuspensionReason::Shutdown)
            ));
        } else if !negotiate {
            assert!(rows.is_empty());
        }
    }
    Ok(())
}
