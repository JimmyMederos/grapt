//! Required-read interruption and reconnect use the actual registry and packet gate.
use super::wire_peer::{self, Reply, Respond, Script, WirePeer};
use super::*;
use grapt_types::{IdToken, InstructionKey};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const LOCATION: &str = "/seat-reconnect";
const CAPABILITY: &str = "RECONNECT_CAPABILITY";
const FIRST_CURSOR: &str = "RECONNECT_CURSOR_INITIAL";
const READY_CURSOR: &str = "RECONNECT_CURSOR_READY";
const READ_MAIL: &str = "Required inbox content from restored connection";

#[derive(Debug, Default)]
struct Ids(AtomicUsize);
impl IdAuthority for Ids {
    fn mint(&self) -> IdToken {
        IdToken::new(format!(
            "recon{:011x}",
            self.0.fetch_add(1, Ordering::SeqCst)
        ))
        .unwrap_or_else(|| panic!("fixture identifier"))
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Bootstrap,
    DropRequiredRead,
    Reconnected,
    WrongFingerprint,
    ColdCursor,
    ColdForeignPrincipal,
    ColdAgain,
    OtherRefusal,
    PartialCold,
}

/// What the fixture server does with one request.
enum Answer {
    Reply(Value),
    /// A notification: nothing is sent.
    Silent,
    /// The connection drops mid-handshake.
    Close,
}

/// One connection's StateEngine server, scripted by `mode`.
struct Server {
    mode: Mode,
    calls: Arc<Mutex<Vec<Value>>>,
    read_completed: bool,
}

impl Server {
    fn answer(&mut self, request: &Value) -> Result<Answer, String> {
        Ok(Answer::Reply(match request["method"].as_str() {
            Some("initialize") => json!({"protocolVersion":grapt_mcp::PROTOCOL_VERSION,
                "capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}),
            Some("notifications/initialized") => return Ok(Answer::Silent),
            Some("tools/list") => json!({"tools":[
                {"name":"stateengine_resume","inputSchema":{"type":"object","properties":{
                    "since":{"type":"string"},"byte_budget":{"type":"integer"},"packet_id":{"type":"string"}}}},
                {"name":"stateengine_msg_list","inputSchema":{"type":"object"}}
            ]}),
            Some("tools/call") => return self.call(&request["params"]),
            _ => return Err("unexpected fixture method".into()),
        }))
    }

    fn cold(&self) -> bool {
        matches!(
            self.mode,
            Mode::ColdCursor | Mode::ColdForeignPrincipal | Mode::ColdAgain
        )
    }

    fn call(&mut self, params: &Value) -> Result<Answer, String> {
        assert_eq!(
            params["_meta"]["stateengine.session-capability-v1"],
            CAPABILITY
        );
        assert!(params["arguments"].get("agent_id").is_none());
        self.calls
            .lock()
            .map_err(|_| "fixture calls")?
            .push(params.clone());
        if let Some(reason) = self.refusal(params) {
            return Ok(Answer::Reply(
                json!({"isError":true,"content":[{"type":"text","text":reason}]}),
            ));
        }
        let body = match params["name"].as_str() {
            Some("stateengine_msg_list") => {
                if matches!(self.mode, Mode::DropRequiredRead) {
                    return Ok(Answer::Close);
                }
                assert_eq!(
                    params["arguments"],
                    json!({"unread_only":true,"select":"newest","limit":20})
                );
                self.read_completed = true;
                json!({"complete":true,"messages":[{"body":READ_MAIL}]})
            }
            Some("stateengine_resume") => self.resume(&params["arguments"]),
            _ => return Err("unexpected fixture tool".into()),
        };
        Ok(Answer::Reply(
            json!({"content":[{"type":"text","text":body.to_string()}]}),
        ))
    }

    /// The reason a resume call is refused, if this mode refuses it.
    fn refusal(&self, params: &Value) -> Option<&'static str> {
        let has_cursor = params["arguments"].get("since").is_some();
        let refuse = params["name"] == "stateengine_resume"
            && ((self.cold() && has_cursor)
                || matches!(self.mode, Mode::ColdAgain | Mode::OtherRefusal)
                || matches!(self.mode, Mode::PartialCold) && self.read_completed);
        if !refuse {
            return None;
        }
        Some(if matches!(self.mode, Mode::OtherRefusal) {
            "temporary refusal"
        } else {
            "continuity cursor handle is absent; call stateengine_resume({}) with no since"
        })
    }

    fn resume(&self, args: &Value) -> Value {
        let cold = self.cold();
        let mode = self.mode;
        let reconnect = matches!(mode, Mode::Reconnected | Mode::WrongFingerprint) || cold;
        let pending = !reconnect && !self.read_completed;
        if pending {
            assert_eq!(args["packet_id"], "reconnect_packet");
            assert!(args.get("since").is_none());
        } else if cold {
            assert!(args.get("since").is_none());
            assert!(args.get("packet_id").is_none());
        } else {
            assert_eq!(
                args["since"],
                if reconnect {
                    READY_CURSOR
                } else {
                    FIRST_CURSOR
                }
            );
            assert!(
                args.get("packet_id").is_none(),
                "a reconnect must continue completed bootstrap"
            );
        }
        let mut body = json!({"schema_version":2,"principal":{
            "project_id":"fixture","agent_id":"agt_fixture","verified":true,
            "identity_fingerprint":if matches!(mode,Mode::WrongFingerprint | Mode::ColdForeignPrincipal) {"foreign-fingerprint"} else {"fixture-fingerprint"}},
            "resume_status":if pending {"needs_read"} else {"ready"},"complete":!pending,
            "cursor":if pending {FIRST_CURSOR} else {READY_CURSOR},
            "required_reads":if pending {vec![json!({"tool":"stateengine_msg_list","arguments":{
                "unread_only":true,"select":"newest","limit":20}})]} else {vec![]},
            "attention":{"task":if reconnect {"Restored current continuity"} else {"Initial continuity"}}});
        if pending {
            body["packet_acknowledgement"] = json!({"state":"acknowledged",
                "packet_id":"reconnect_packet","recorded":true});
        }
        body
    }
}

/// The one StateEngine endpoint the fixture's declaration names. Each
/// connection the test opens rescripts it, as a restarted server would be.
struct Endpoint(Arc<Mutex<Server>>);

impl Script for Endpoint {
    fn respond<'a>(&'a mut self, request: &'a Value) -> Respond<'a> {
        Box::pin(async move {
            let answer = self
                .0
                .lock()
                .map_err(|_| "fixture server")?
                .answer(request)?;
            Ok(match answer {
                Answer::Reply(result) => {
                    Reply::Frame(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                }
                Answer::Silent => Reply::Silent,
                Answer::Close => Reply::Close,
            })
        })
    }
}

struct Fixture {
    packet: packet::tests::Fixture,
    inbox: crate::application::test_gateway::TestGateway,
    custody: Arc<Mutex<SessionCapabilities>>,
    registry: Arc<McpRegistry>,
    session: SessionId,
    calls: Arc<Mutex<Vec<Value>>>,
    server: Arc<Mutex<Server>>,
    endpoint: Option<WirePeer>,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let bytes = format!(
            "packet_id: reconnect_packet\nAdmitted fixture task. {CAPABILITY} {FIRST_CURSOR}\n"
        );
        let packet = packet::tests::Fixture::new(bytes.as_bytes())?;
        let session: SessionId = "ses_seat_reconnect".parse()?;
        let mut store = grapt_store::EventStore::open_in_memory()?;
        for (key, value) in [
            (
                "stateengine-identity",
                json!({"scope":"project","project_id":"fixture","agent_id":"agt_fixture"})
                    .to_string(),
            ),
            (
                "stateengine-packet",
                packet.pointer(bytes.as_bytes()).to_string(),
            ),
        ] {
            InstructionService::put_entry(
                &mut store,
                &session,
                &InstructionKey::new(key).ok_or("key")?,
                &value,
                1,
            )?;
        }
        let mut custody = SessionCapabilities::default();
        custody.put(session.clone(), CAPABILITY)?;
        Ok(Self {
            packet,
            session,
            inbox: crate::application::test_gateway::TestGateway::start(store)?,
            custody: Arc::new(Mutex::new(custody)),
            registry: Arc::new(grapt_extensions::mcp::registry(Arc::new(
                grapt_store::SystemClock,
            ))?),
            calls: Arc::new(Mutex::new(Vec::new())),
            server: Arc::new(Mutex::new(Server {
                mode: Mode::Bootstrap,
                calls: Arc::new(Mutex::new(Vec::new())),
                read_completed: false,
            })),
            endpoint: None,
        })
    }

    /// A fresh connection to a server scripted by `mode`.
    async fn connect(&mut self, mode: Mode) -> Result<ResumeContext, Box<dyn std::error::Error>> {
        *self.server.lock().map_err(|_| "fixture server")? = Server {
            mode,
            calls: self.calls.clone(),
            read_completed: false,
        };
        let declaration = match &self.endpoint {
            Some(endpoint) => {
                // The registry restarts the same approved server, as it does
                // after a fresh login, so this is a new incarnation of it.
                self.registry
                    .retire_server("stateengine", &endpoint.url)
                    .await;
                wire_peer::declaration(endpoint)
            }
            None => {
                let endpoint = wire_peer::serve(Endpoint(Arc::clone(&self.server)), 64).await?;
                let declaration = wire_peer::declaration(&endpoint);
                self.endpoint = Some(endpoint);
                declaration
            }
        };
        let declarations = BTreeMap::from([("stateengine".into(), declaration)]);
        let published = self
            .registry
            .with_status_at(LOCATION, LOCATION, &declarations, |entries| {
                grapt_extensions::mcp::tool_definitions(entries, &[])
            })
            .await;
        Ok(ResumeContext::new(
            (
                self.session.clone(),
                AgentId::new("fixture").ok_or("agent")?,
                LOCATION.into(),
            ),
            (
                self.inbox.gateway(),
                self.custody.clone(),
                self.registry.clone(),
            ),
            Arc::new(published),
            Arc::new(Ids::default()),
        ))
    }

    fn count(&self) -> Result<usize, Box<dyn std::error::Error>> {
        Ok(self.calls.lock().map_err(|_| "fixture calls")?.len())
    }

    async fn close(self) -> TestResult {
        drop(self.registry);
        if let Some(endpoint) = self.endpoint {
            endpoint.finish().await?;
        }
        Ok(())
    }
}

fn text(resume: &mut ResumeContext) -> Result<String, Box<dyn std::error::Error>> {
    let CodexInputItem::Message(message) = resume.take_input()?.ok_or("missing continuity")? else {
        return Err("wrong context type".into());
    };
    assert!(!message.content.contains(CAPABILITY));
    assert!(!message.content.contains(FIRST_CURSOR));
    assert!(!message.content.contains(READY_CURSOR));
    assert_eq!(resume.take_input(), Err(ContinuityUnavailable::Incomplete));
    Ok(message.content)
}

#[tokio::test]
async fn required_inbox_disconnect_recovers_with_the_same_verified_packet() -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut failed = fixture.connect(Mode::DropRequiredRead).await?;
    assert_eq!(
        failed.refresh().await,
        Err(ContinuityUnavailable::Transport)
    );
    assert_eq!(failed.take_input(), Err(ContinuityUnavailable::Incomplete));
    assert!(fixture
        .custody
        .lock()
        .map_err(|_| "custody")?
        .resumes
        .is_empty());
    assert_eq!(fixture.count()?, 2);
    std::fs::remove_file(&fixture.packet.path)?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), failed.refresh()).await?,
        Err(ContinuityUnavailable::Transport),
        "an absent server must settle without looping or publishing partial context"
    );
    assert_eq!(failed.take_input(), Err(ContinuityUnavailable::Incomplete));
    assert_eq!(fixture.count()?, 2);
    drop(failed);
    let mut restored = fixture.connect(Mode::Bootstrap).await?;
    restored.refresh().await?;
    let content = text(&mut restored)?;
    assert_eq!(content.matches(READ_MAIL).count(), 1);
    assert_eq!(content.matches("Admitted fixture task.").count(), 1);
    assert_eq!(fixture.count()?, 5);
    restored.refresh().await?;
    assert_eq!(text(&mut restored)?, content);
    assert_eq!(
        fixture.count()?,
        5,
        "completed bootstrap must not replay required reads"
    );
    drop(restored);
    fixture.close().await
}

#[tokio::test]
async fn reconnect_refreshes_completed_bootstrap_without_reack_or_private_handle_resurrection(
) -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut initial = fixture.connect(Mode::Bootstrap).await?;
    initial.refresh().await?;
    assert!(text(&mut initial)?.contains(READ_MAIL));
    assert_eq!(fixture.count()?, 3);
    drop(initial);
    std::fs::remove_file(&fixture.packet.path)?;
    let mut reconnected = fixture.connect(Mode::Reconnected).await?;
    reconnected.refresh().await?;
    let content = text(&mut reconnected)?;
    assert!(content.contains("Restored current continuity"));
    assert!(!content.contains("Initial continuity"));
    assert_eq!(fixture.count()?, 4);
    reconnected.refresh().await?;
    assert_eq!(text(&mut reconnected)?, content);
    assert_eq!(fixture.count()?, 4);
    drop(reconnected);
    let mut foreign = fixture.connect(Mode::WrongFingerprint).await?;
    assert_eq!(
        foreign.refresh().await,
        Err(ContinuityUnavailable::Principal)
    );
    assert_eq!(foreign.take_input(), Err(ContinuityUnavailable::Incomplete));
    assert_eq!(fixture.count()?, 5);
    drop(foreign);
    fixture.close().await
}

#[test]
fn only_committed_non_incognito_identity_requires_continuity_startup() -> TestResult {
    let session: SessionId = "ses_startup_binding".parse()?;
    let unreadable = Inbox::new(grapt_store::EventStore::open_in_memory()?)?;
    assert!(matches!(
        is_required(&unreadable, &session),
        Err(ContinuityUnavailable::Binding)
    ));
    let mut initialized = grapt_store::EventStore::open_in_memory()?;
    InstructionService::put_entry(
        &mut initialized,
        &session,
        &InstructionKey::new("fixture-context").ok_or("context key")?,
        "An ordinary instruction without a StateEngine binding",
        1,
    )?;
    let empty = Inbox::new(initialized)?;
    assert!(!is_required(&empty, &session)?);
    for (identity, expected) in [
        (
            r#"{"scope":"project","project_id":"fixture","agent_id":"agt_fixture"}"#,
            Some(true),
        ),
        (r#"{"scope":"incognito"}"#, Some(false)),
        ("{", None),
    ] {
        let mut store = grapt_store::EventStore::open_in_memory()?;
        InstructionService::put_entry(
            &mut store,
            &session,
            &InstructionKey::new("stateengine-identity").ok_or("identity key")?,
            identity,
            1,
        )?;
        let inbox = Inbox::new(store)?;
        let actual = is_required(&inbox, &session);
        match expected {
            Some(expected) => assert_eq!(actual?, expected),
            None => assert!(matches!(actual, Err(ContinuityUnavailable::Binding))),
        }
    }
    Ok(())
}

#[tokio::test]
async fn lost_cursor_recovers_cold_without_reacknowledging_the_packet() -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut initial = fixture.connect(Mode::Bootstrap).await?;
    initial.refresh().await?;
    text(&mut initial)?;
    drop(initial);
    std::fs::remove_file(&fixture.packet.path)?;
    let mut restored = fixture.connect(Mode::ColdCursor).await?;
    restored.refresh().await?;
    let content = text(&mut restored)?;
    assert!(content.contains("Restored current continuity"));
    assert!(!content.contains(READ_MAIL));
    assert!(!content.contains("Initial continuity"));
    assert_eq!(fixture.count()?, 5);
    restored.refresh().await?;
    assert_eq!(text(&mut restored)?, content);
    assert_eq!(fixture.count()?, 5);
    drop(restored);
    fixture.close().await
}

#[tokio::test]
async fn cold_resume_preserves_principal_and_refuses_repeated_or_other_errors() -> TestResult {
    for (mode, expected, count) in [
        (
            Mode::ColdForeignPrincipal,
            ContinuityUnavailable::Principal,
            5,
        ),
        (Mode::ColdAgain, ContinuityUnavailable::Transport, 5),
        (Mode::OtherRefusal, ContinuityUnavailable::Transport, 4),
    ] {
        let mut fixture = Fixture::new()?;
        let mut initial = fixture.connect(Mode::Bootstrap).await?;
        initial.refresh().await?;
        text(&mut initial)?;
        drop(initial);
        let mut refused = fixture.connect(mode).await?;
        assert_eq!(refused.refresh().await, Err(expected));
        assert_eq!(refused.take_input(), Err(ContinuityUnavailable::Incomplete));
        assert_eq!(fixture.count()?, count);
        drop(refused);
        fixture.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn lost_cursor_after_required_read_cannot_restart_partial_context() -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut partial = fixture.connect(Mode::PartialCold).await?;
    assert_eq!(
        partial.refresh().await,
        Err(ContinuityUnavailable::Transport)
    );
    assert_eq!(partial.take_input(), Err(ContinuityUnavailable::Incomplete));
    assert_eq!(fixture.count()?, 3);
    assert!(fixture
        .custody
        .lock()
        .map_err(|_| "custody")?
        .resumes
        .is_empty());
    drop(partial);
    fixture.close().await
}
