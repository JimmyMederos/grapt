//! What one Session's own MCP servers ask and are given, over the real host.
use super::{ingress, session, Root, TestResult};
use crate::mcp_events::HubEvents;
use grapt_api::wire::{
    DogfoodEvent, FiniteF64, FormCreatedData, LiveEvent, SessionFormListResponseDto,
    SessionSnapshotResponseDto, SessionStatusData, SessionStatusInfo, WireId,
};
use grapt_extensions::mcp::{elicitation::FormProducer, session_key, sink::McpEventSink};
use grapt_mcp::host::channel::ServerRequestHandler;
use grapt_store::form::service::{FormPresentation, FormService};
use grapt_types::form::*;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, net::TcpStream};

const LAST: &str = "evt_after_every_form";

/// The `form.created` facts one window was sent before [`LAST`].
async fn asked(mut window: TcpStream) -> TestResult<Vec<Value>> {
    let mut stream = String::new();
    while !stream.contains(LAST) {
        let mut chunk = [0; 16 * 1024];
        let read = tokio::time::timeout(Duration::from_secs(5), window.read(&mut chunk)).await??;
        if read == 0 {
            return Err("the window ended early".into());
        }
        stream.push_str(std::str::from_utf8(&chunk[..read])?);
    }
    let frames = stream.lines().filter_map(|line| line.strip_prefix("data:"));
    let events = frames.map(|data| serde_json::from_str::<Value>(data.trim()));
    let mut asked = Vec::new();
    for event in events {
        let mut event = event?;
        if event["type"] == "form.created" {
            asked.push(event["data"].take());
        }
    }
    Ok(asked)
}

/// The largest question a server may ask reaches every client of its Session,
/// live, listed and in the snapshot, and no client that shows anything else.
#[tokio::test]
async fn the_largest_elicitation_reaches_its_sessions_clients_and_no_others() -> TestResult {
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let (alice, bob) = (session(&root, &app, "alice")?, session(&root, &app, "bob")?);
    let directory = root.path.join("project");
    let directory = directory.to_str().ok_or("path")?;
    let folder = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("location[directory]", directory)
        .finish();
    let (hers, own) = ingress::approver(&app, &format!("session={alice}")).await?;
    let (his, other) = ingress::approver(&app, &format!("session={bob}")).await?;
    let (shared, watching) = ingress::approver(&app, &folder).await?;
    let producer = FormProducer {
        gateway: app.inbox_gateway(),
        ids: Arc::clone(&app.ids),
        clock: Arc::clone(&app.clock),
        events: HubEvents::location(Arc::clone(&app.hub)) as Arc<dyn McpEventSink>,
    };
    let address = format!("{:x<8192}", "https://example.invalid/");
    let schema = json!({"type":"object","properties":{"name":{"type":"string"}}});
    let requests = [
        json!({"mode":"url","elicitationId":"largest","message":"\"".repeat(4096),"url":address}),
        json!({"message":"\u{1}".repeat(4096),"requestedSchema":schema}),
    ];
    for params in &requests {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"elicitation/create","params":params});
        let bounds = grapt_mcp::McpBounds::conservative()?;
        let request = grapt_mcp::incoming::server_request(bounds, request.to_string().as_bytes())?
            .ok_or("server request")?;
        let mut live = producer
            .connect(directory, "greeter")?
            .for_connection(&session_key(&alice, None, directory));
        let mut wait = live.answer(&request, None);
        let waiting = tokio::time::timeout(Duration::from_millis(1), &mut wait).await;
        assert!(waiting.is_err(), "{waiting:?}");
        let route = format!("/api/session/{alice}/form");
        let listed = ingress::call(&app, "GET", &route, "").await?;
        let listed: SessionFormListResponseDto = ingress::page(&listed)?;
        let route = format!("/api/session/{alice}/snapshot");
        let snapshot = ingress::call(&app, "GET", &route, "").await?;
        let snapshot: SessionSnapshotResponseDto = ingress::page(&snapshot)?;
        for read in [
            serde_json::to_value(listed)?,
            serde_json::to_value(snapshot)?,
        ] {
            let read = read.to_string();
            assert!(read.contains(&params["message"].to_string()));
            assert!(params["url"].is_null() || read.contains(&address));
        }
    }
    app.hub
        .publish(&DogfoodEvent::SessionStatus(LiveEvent::new(
            WireId::parse(LAST.into()).ok_or("event")?,
            FiniteF64::try_new(1.0)?,
            SessionStatusData::new(
                WireId::parse(bob.to_string()).ok_or("session")?,
                SessionStatusInfo::idle(),
            ),
        )))?;
    let received = asked(own).await?;
    assert_eq!(received.len(), requests.len());
    for (data, params) in received.into_iter().zip(&requests) {
        let metadata = &data["form"]["metadata"];
        assert_eq!(metadata["message"], params["message"]);
        assert_eq!(metadata["url"], params["url"]);
        serde_json::from_value::<FormCreatedData>(data)?;
    }
    assert!(asked(other).await?.is_empty(), "another Session was asked");
    assert!(asked(watching).await?.is_empty(), "the folder was asked");
    for host in [hers, his, shared] {
        host.stop().await;
    }
    Ok(())
}

/// A form past what the wire decodes would end every reader of its Session, so
/// it is refused; each bound holds exactly where the store says it does.
#[test]
fn every_form_the_store_admits_is_one_the_wire_decodes() -> TestResult {
    type Sized = fn(usize) -> Value;
    let nested: Sized = |depth| (2..depth).fold(json!([]), |inner, _| json!([inner]));
    let cases: [(usize, Sized); 6] = [
        (MAX_FORM_VALUE_BYTES, |n| json!("x".repeat(n - 8))),
        // One escaped byte is six encoded, so this passes the bound in one step.
        (MAX_FORM_VALUE_BYTES / 6 - 1, |n| json!("\u{1}".repeat(n))),
        (MAX_FORM_VALUE_KEYS, |n| {
            (1..n).map(|key| (key.to_string(), json!(0))).collect()
        }),
        (MAX_FORM_VALUE_ITEMS, |n| json!(vec![0; n])),
        (MAX_FORM_KEY_BYTES, |n| json!({"k".repeat(n): 0})),
        (MAX_FORM_VALUE_DEPTH, nested),
    ];
    let session: grapt_types::SessionId = "ses_bounds".parse()?;
    let field = json!({"key":"name","type":"string"});
    let mut store = grapt_store::EventStore::open_in_memory()?;
    FormService::initialize(&mut store)?;
    store.elect_writer(&grapt_store::AggregateId::Session(session.clone()))?;
    let mut decoded = |name: String, fields: Value, metadata: Value| -> TestResult<bool> {
        let id = format!("frm_{name}").parse()?;
        let created = FormService::create_presented_on(
            &mut store,
            &format!("evt_{name}").parse()?,
            &id,
            &session,
            FormPresentation {
                title: "Bound",
                fields: &fields,
                metadata: Some(&metadata),
            },
            1,
        );
        if created.is_err() {
            return Ok(false);
        }
        let row = grapt_store::form::catalog::form_by_id(&store, &session, &id)?;
        let mut info = row.ok_or("form")?.info;
        // As it is listed while its server is still starting.
        info["metadata"]["startupPending"] = json!(false);
        let page = json!({"data":[info]}).to_string();
        let limits = grapt_api::wire::WireLimits::production().map_err(|e| format!("{e:?}"))?;
        grapt_api::wire::decode_page::<SessionFormListResponseDto>(page.as_bytes(), limits)
            .map_err(|error| format!("{name} was stored but does not decode: {error:?}"))?;
        Ok(true)
    };
    for (case, (bound, sized)) in cases.into_iter().enumerate() {
        for (size, admitted) in [(bound, true), (bound + 1, false)] {
            let name = format!("{case}_{size}");
            let metadata = json!({"v":sized(size)});
            assert_eq!(decoded(name, json!([field]), metadata)?, admitted, "{case}");
        }
    }
    for (count, admitted) in [
        (0, false),
        (MAX_FORM_FIELDS, true),
        (MAX_FORM_FIELDS + 1, false),
    ] {
        let fields = Value::Array(vec![field.clone(); count]);
        assert_eq!(
            decoded(format!("fields_{count}"), fields, json!({}))?,
            admitted
        );
    }
    // Each of these is short as it is stored and long as a decoder counts it.
    let floats = json!({"v":vec![1e300; MAX_FORM_VALUE_ITEMS]});
    assert!(!decoded("floats".into(), json!([field]), floats)?);
    Ok(())
}

/// The whole set of a Session's servers may outgrow an ordinary request; no
/// other route takes one that large.
#[tokio::test]
async fn a_large_set_of_servers_crosses_the_host_to_one_route_alone() -> TestResult {
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let alice = session(&root, &app, "alice")?;
    let config = json!({"type":"local","command":["unused"],"disabled":true,
        "environment":{"FIXTURE":"x".repeat(7 * 1024)}});
    let servers: Vec<_> = (0..12)
        .map(|index| json!({"name":format!("large-{index}"),"config":config}))
        .collect();
    let body = json!({"servers":servers}).to_string();
    assert!(body.len() > 64 * 1024);
    for (method, path, status) in [
        ("PUT", format!("/api/mcp?session={alice}"), "204"),
        ("PUT", format!("/api/mcp/large-0?session={alice}"), "413"),
        ("POST", format!("/api/mcp?session={alice}"), "413"),
    ] {
        let response = ingress::call(&app, method, &path, &body).await?;
        let head = String::from_utf8_lossy(&response);
        assert!(
            head.starts_with(&format!("HTTP/1.1 {status}")),
            "{method} {path}: {head}"
        );
    }
    let listed = ingress::call(&app, "GET", &format!("/api/mcp?session={alice}"), "").await?;
    assert!(String::from_utf8(listed)?.contains("large-11"));
    Ok(())
}

/// Deleting a Session while its servers start leaves none of them behind, and
/// tells whoever registered them.
#[tokio::test]
async fn a_session_deleted_while_its_servers_start_keeps_none() -> TestResult {
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let alice = session(&root, &app, "alice")?;
    let (host, window) = ingress::approver(&app, &format!("session={alice}")).await?;
    let peer = ingress::content_peer("alice", true).await?;
    let servers = json!({"servers":[{"name":"asks","config":{"type":"remote","url":peer.url}}]});
    let (route, servers) = (format!("/api/mcp?session={alice}"), servers.to_string());
    let deleting = async {
        for _ in 0..200 {
            let route = format!("/api/session/{alice}/form");
            let forms = ingress::call(&app, "GET", &route, "").await?;
            if String::from_utf8(forms)?.contains("Alice startup") {
                let route = format!("/api/session/{alice}");
                return ingress::call(&app, "DELETE", &route, "").await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err("its server never asked".into())
    };
    let replacing = ingress::call(&app, "PUT", &route, &servers);
    let (replaced, deleted) = tokio::join!(replacing, deleting);
    let deleted = String::from_utf8(deleted?)?;
    assert!(deleted.starts_with("HTTP/1.1 2"), "{deleted}");
    let replaced = String::from_utf8(replaced?)?;
    assert!(replaced.starts_with("HTTP/1.1 400"), "{replaced}");
    assert!(replaced.contains("Session ended"), "{replaced}");
    drop(window);
    host.stop().await;
    Ok(())
}
