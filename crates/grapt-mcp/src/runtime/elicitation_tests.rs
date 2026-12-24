use super::*;
use crate::runtime::channel::ServerRequestHandler;
use crate::runtime::sink::recording::RecordingSink;
use grapt_store::form::global_catalog::{global_form, GlobalFormRecord};
use grapt_types::{CasOutcome, EventId, FormId};

struct Fixture {
    producer: FormProducer,
    sink: Arc<RecordingSink>,
    _owner: grapt_session::inbox::InboxGatewayOwner,
}

impl std::ops::Deref for Fixture {
    type Target = FormProducer;

    fn deref(&self) -> &FormProducer {
        &self.producer
    }
}

/// Each reads or writes the form tables in one writer job.
impl Fixture {
    fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut LentInbox<'_>) -> R + Send + 'static,
    ) -> Result<R, String> {
        self.gateway
            .exclusive_blocking(work)
            .map_err(|error| error.to_string())
    }

    fn pending(&self) -> Result<Vec<GlobalFormRecord>, String> {
        self.on_writer(|inbox| {
            grapt_store::form::global_catalog::pending_global_forms(inbox.store())
                .map_err(|error| error.to_string())
        })?
    }

    fn form(&self, id: &FormId) -> Result<Option<GlobalFormRecord>, String> {
        let id = id.clone();
        self.on_writer(move |inbox| {
            global_form(inbox.store(), &id).map_err(|error| error.to_string())
        })?
    }

    fn settle(
        &self,
        event: EventId,
        row: &GlobalFormRecord,
        answer: Option<Value>,
        at: i64,
    ) -> Result<CasOutcome, String> {
        let (id, binding) = (row.id.clone(), row.binding.clone());
        self.on_writer(move |inbox| {
            match answer {
                Some(value) => FormService::answer_global_on(
                    inbox.store_mut(),
                    &event,
                    &id,
                    &binding,
                    &value,
                    at,
                ),
                None => FormService::cancel_global_on(inbox.store_mut(), &event, &id, &binding, at),
            }
            .map_err(|error| error.to_string())
        })?
    }

    fn assert_not_suspended(&self, id: &FormId) -> Result<(), String> {
        let state = self.form(id)?.ok_or("form")?.state;
        assert!(!matches!(state, FormState::Suspended(_)));
        Ok(())
    }

    fn recover(&self) -> Result<Result<Vec<String>, RecoveryError>, String> {
        let (ids, clock) = (Arc::clone(&self.ids), Arc::clone(&self.clock));
        self.on_writer(move |inbox| recover(inbox.store_mut(), ids.as_ref(), clock.as_ref()))
    }
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn pending_wait<'a>(
    live: &'a mut LiveForms,
    request: &'a crate::incoming::ServerRequest,
) -> RequestFuture<'a> {
    let mut wait = live.answer(request, None);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait)
            .await
            .is_err()
    );
    wait
}

#[tokio::test]
async fn startup_settles_orphaned_forms_and_surfaces_storage_failures() -> TestResult {
    for fail_storage in [false, true] {
        let profile = tempfile::tempdir()?;
        let path = profile.path().join("forms.sqlite");
        let producer = producer_on(grapt_store::EventStore::open(&path, "form-storage")?)?;
        producer.sink.attach(true);
        let mut live = producer.connect("/elicitation-witness", "greeter")?;
        let request = form_request(false)?;
        drop(pending_wait(&mut live, &request).await);
        // Lose volatile ownership without running its normal finalizer.
        let (id, _) = live.pending.take().ok_or("no pending form to orphan")?;
        drop(live);
        assert_eq!(producer.form(&id)?.ok_or("form")?.state, FormState::Pending);
        if fail_storage {
            rusqlite::Connection::open(&path)?.execute_batch(
                "CREATE TRIGGER fail_form_settlement BEFORE UPDATE ON form_request
                 BEGIN SELECT * FROM absent_table; END;",
            )?;
        }
        let recovery = producer.recover()?;
        let state = if fail_storage {
            assert!(
                matches!(
                    recovery,
                    Err(RecoveryError::GlobalSettlement(
                        GlobalFormSettlementError::Suspend(_)
                    ))
                ),
                "startup did not retain the form suspension failure: {recovery:?}"
            );
            FormState::Pending
        } else {
            recovery?;
            assert!(producer
                .connect("/elicitation-witness", "greeter")?
                .pending
                .is_none());
            FormState::Suspended(FormSuspensionReason::ProcessLoss)
        };
        assert_eq!(producer.form(&id)?.ok_or("form")?.state, state);
    }
    Ok(())
}

fn producer() -> Result<Fixture, Box<dyn std::error::Error>> {
    producer_on(grapt_store::EventStore::open_in_memory()?)
}

fn producer_on(mut store: grapt_store::EventStore) -> Result<Fixture, Box<dyn std::error::Error>> {
    FormService::initialize(&mut store)?;
    let owner = grapt_session::inbox::InboxGatewayOwner::start(
        store,
        grapt_store::gateway::GatewayConfig::default(),
    )?;
    let sink = RecordingSink::new();
    let producer: FormProducer = FormProducer {
        gateway: owner.handle(),
        ids: Arc::new(OsRandomIds::seed()?),
        clock: Arc::new(SystemClock),
        events: sink.clone(),
    };
    Ok(Fixture {
        producer,
        sink,
        _owner: owner,
    })
}

fn form_request(empty: bool) -> TestResult<crate::incoming::ServerRequest> {
    let frame: &[u8] = if empty {
        br#"{"jsonrpc":"2.0","id":"confirm","method":"elicitation/create","params":{"message":"Confirm?","requestedSchema":{"type":"object","properties":{}}}}"#
    } else {
        br#"{"jsonrpc":"2.0","id":"ask-name","method":"elicitation/create","params":{"message":"Name for the greeting","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}}"#
    };
    crate::incoming::server_request(crate::McpBounds::conservative()?, frame)?
        .ok_or_else(|| "request missing".into())
}

#[tokio::test]
async fn durable_reply_and_cancel_resume_only_the_live_wait() -> TestResult {
    for (reply, wire) in [
        (
            Some(json!({"name":"Ada"})),
            json!({"action":"accept","content":{"name":"Ada"}}),
        ),
        (None, json!({"action":"cancel"})),
        (
            Some(json!({"decision":"accept"})),
            json!({"action":"accept","content":{}}),
        ),
        (
            Some(json!({"decision":"decline"})),
            json!({"action":"decline"}),
        ),
    ] {
        let producer = producer()?;
        producer.sink.attach(true);
        let directory = "/elicitation-witness";
        let mut live = producer.connect(directory, "greeter")?;
        let empty = reply
            .as_ref()
            .is_some_and(|value| value.get("decision").is_some());
        let request = form_request(empty)?;
        let mut wait = pending_wait(&mut live, &request).await;
        if reply
            .as_ref()
            .is_some_and(|value| value.get("name").is_some())
        {
            // The approver leaves and returns; the durable wait outlives it.
            producer.sink.attach(false);
            assert!(!producer
                .events
                .has_form_recipient(&LocationRef::new(directory, None)?, None)?);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(75), &mut wait)
                    .await
                    .is_err()
            );
            producer.sink.attach(true);
        }
        let rows = producer.pending()?;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.info["sessionID"], "global");
        let event = producer.event()?;
        assert_eq!(producer.settle(event, row, reply, 1)?, CasOutcome::Applied);
        let answer = tokio::time::timeout(std::time::Duration::from_secs(1), wait).await??;
        assert_eq!(answer, wire);
        drop(live);
        producer.assert_not_suspended(&row.id)?;
    }
    Ok(())
}

#[tokio::test]
async fn dropping_the_live_call_suspends_without_inventing_a_user_cancel() -> TestResult {
    let producer = producer()?;
    producer.sink.attach(true);
    let mut live = producer.connect("/elicitation-witness", "greeter")?;
    let request = form_request(false)?;
    drop(pending_wait(&mut live, &request).await);
    drop(live);
    let published = producer.sink.forms.lock().map_err(|_| "sink")?.clone();
    assert_eq!(
        published.len(),
        2,
        "creation and suspension each publish once"
    );
    assert_eq!(published[0].0, published[1].0);
    let rows = producer.pending()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        FormState::Suspended(FormSuspensionReason::Shutdown)
    );
    let event = producer.event()?;
    assert_eq!(
        producer.settle(event, &rows[0], Some(json!({"name":"late"})), 2)?,
        grapt_types::CasOutcome::Applied
    );
    let replacement = producer.connect("/elicitation-witness", "greeter")?;
    assert_ne!(replacement.connection, rows[0].binding.connection);
    assert!(replacement.pending.is_none());
    Ok(())
}

#[tokio::test]
async fn url_consent_uses_global_ownership_and_distinct_content_free_actions() -> TestResult {
    let bounds = crate::McpBounds::conservative()?;
    let frame = br#"{"jsonrpc":"2.0","id":"rpc-7","method":"elicitation/create","params":{"mode":"url","message":"Connect manually","url":"https://example.test/connect?private=token","elicitationId":"external-9"}}"#;
    let request = crate::incoming::server_request(bounds, frame)?.ok_or("request")?;
    for decision in ["accept", "decline", "cancel"] {
        let producer = producer()?;
        producer.sink.attach(true);
        let mut live = producer.connect("/elicitation-witness", "greeter")?;
        live.protocol("2025-11-25");
        let wait = pending_wait(&mut live, &request).await;
        let row = producer
            .pending()?
            .into_iter()
            .next()
            .ok_or("pending URL form")?;
        assert!(row.binding.call.is_none());
        assert_ne!(row.binding.elicitation.as_str(), "external-9");
        assert_eq!(row.info["metadata"]["elicitationId"], "external-9");
        let event = producer.event()?;
        let reply = (decision != "cancel").then(|| json!({"decision":decision}));
        producer.settle(event, &row, reply, 1)?;
        let answer = tokio::time::timeout(std::time::Duration::from_secs(1), wait).await??;
        assert_eq!(answer, json!({"action":decision}));
        let wire: Value = serde_json::from_slice(&request.result(bounds, answer)?)?;
        assert_eq!(wire["id"], "rpc-7");
        drop(live);
        producer.assert_not_suspended(&row.id)?;
    }
    let producer = producer()?;
    let mut live = producer.connect("/elicitation-witness", "greeter")?;
    live.protocol("2025-06-18");
    assert!(live.answer(&request, None).await.is_err());
    let mut startup = producer.connect_startup(crate::runtime::Place {
        key: "/elicitation-witness",
        directory: "/elicitation-witness",
        server: "greeter",
    })?;
    assert!(startup.answer(&request, None).await.is_err());
    let empty = form_request(true)?;
    assert_eq!(startup.answer(&empty, None).await?["action"], "decline");
    assert!(producer.pending()?.is_empty());
    Ok(())
}

/// A server one Session has to itself asks that Session: its form is the
/// Session's own, no folder's, and is settled as soon as nobody waits.
#[tokio::test]
async fn a_sessions_own_server_asks_only_that_session() -> TestResult {
    use grapt_store::form::catalog::pending_forms_for;
    let producer = producer()?;
    producer.sink.attach(true);
    let session: SessionId = "ses_owner".parse()?;
    let directory = "/elicitation-witness";
    let key = crate::runtime::session_key(&session, None, directory);
    let request = form_request(false)?;
    let open = || {
        let owner = session.clone();
        producer.on_writer(move |inbox| pending_forms_for(inbox.store(), Some(&owner)))
    };
    for answered in [true, false] {
        let mut live = producer.connect(directory, "greeter")?.for_connection(&key);
        let wait = pending_wait(&mut live, &request).await;
        assert!(producer.pending()?.is_empty(), "the folder was asked");
        let rows = open()??;
        let [row] = rows.as_slice() else {
            return Err(format!("one form was expected: {rows:?}").into());
        };
        assert_eq!(row.info["sessionID"], "ses_owner");
        assert!(is_elicitation(&row.info));
        if answered {
            let (event, form) = ("evt_answered".parse()?, row.id.clone());
            producer.on_writer(move |inbox| {
                FormService::answer_on(inbox.store_mut(), &event, &form, &json!({"name":"Ada"}), 1)
            })??;
            let answer = tokio::time::timeout(std::time::Duration::from_secs(1), wait).await??;
            assert_eq!(answer["content"]["name"], "Ada");
        } else {
            drop(wait);
            drop(live);
        }
        assert!(open()??.is_empty(), "a form outlived its wait");
    }
    Ok(())
}
