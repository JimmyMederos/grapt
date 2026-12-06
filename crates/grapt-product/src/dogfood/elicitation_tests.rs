use super::super::mcp::channel::ServerRequestHandler;
use super::*;
use crate::dogfood::test_gateway::TestGateway;
use grapt_form::global_catalog::GlobalFormRecord;
use grapt_types::{CasOutcome, EventId, FormId};

struct Fixture {
    producer: FormProducer,
    inbox: TestGateway,
}

impl std::ops::Deref for Fixture {
    type Target = FormProducer;

    fn deref(&self) -> &FormProducer {
        &self.producer
    }
}

/// Each reads or writes the form tables in one writer job.
impl Fixture {
    fn pending(&self) -> Result<Vec<GlobalFormRecord>, String> {
        self.inbox.on_writer(|inbox| {
            grapt_form::global_catalog::pending_global_forms(inbox.store())
                .map_err(|error| error.to_string())
        })?
    }

    fn form(&self, id: &FormId) -> Result<Option<GlobalFormRecord>, String> {
        let id = id.clone();
        self.inbox.on_writer(move |inbox| {
            global_form(inbox.store(), &id).map_err(|error| error.to_string())
        })?
    }

    fn answer(
        &self,
        event: EventId,
        row: &GlobalFormRecord,
        value: Value,
        at: i64,
    ) -> Result<CasOutcome, String> {
        let (id, binding) = (row.id.clone(), row.binding.clone());
        self.inbox.on_writer(move |inbox| {
            FormService::answer_global_on(inbox.store_mut(), &event, &id, &binding, &value, at)
                .map_err(|error| error.to_string())
        })?
    }

    fn cancel(
        &self,
        event: EventId,
        row: &GlobalFormRecord,
        at: i64,
    ) -> Result<CasOutcome, String> {
        let (id, binding) = (row.id.clone(), row.binding.clone());
        self.inbox.on_writer(move |inbox| {
            FormService::cancel_global_on(inbox.store_mut(), &event, &id, &binding, at)
                .map_err(|error| error.to_string())
        })?
    }

    fn recover(&self) -> Result<Vec<String>, String> {
        let (ids, clock) = (Arc::clone(&self.ids), Arc::clone(&self.clock));
        self.inbox
            .on_writer(move |inbox| recover(inbox.store_mut(), ids.as_ref(), clock.as_ref()))?
    }
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn startup_suspends_an_orphaned_durable_form_without_recreating_its_wait() -> TestResult {
    let producer = producer()?;
    let mut live = producer.connect("/elicitation-witness", "greeter")?;
    let request = request()?;
    let mut wait = live.answer(&request, None);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait)
            .await
            .is_err()
    );
    drop(wait);
    // Discard volatile ownership without a finalizer, leaving the durable
    // input the startup reconciler must consume.
    let id = live.pending.take().ok_or("no pending form to orphan")?;
    drop(live);
    assert_eq!(producer.form(&id)?.ok_or("form")?.state, FormState::Pending);
    producer.recover()?;
    assert_eq!(
        producer.form(&id)?.ok_or("form")?.state,
        FormState::Suspended(FormSuspensionReason::ProcessLoss)
    );
    let next = producer.connect("/elicitation-witness", "greeter")?;
    assert!(next.pending.is_none());
    Ok(())
}

/// The database failing under a form's settlement fails startup instead of
/// leaving the form unsettled behind a warning.
#[tokio::test]
async fn a_database_failure_settling_a_lost_form_fails_startup() -> TestResult {
    let path = std::env::temp_dir().join(format!(
        "grapt-form-storage-failure-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let producer = producer_on(grapt_store::EventStore::open(&path, "form-storage")?)?;
    let mut live = producer.connect("/elicitation-witness", "greeter")?;
    let request = request()?;
    let mut wait = live.answer(&request, None);
    let _pending = tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait).await;
    drop(wait);
    let id = live.pending.take().ok_or("no pending form to orphan")?;
    drop(live);
    // An engine error on the settling UPDATE, from outside the store.
    rusqlite::Connection::open(&path)?.execute_batch(
        "CREATE TRIGGER fail_form_settlement BEFORE UPDATE ON form_request
         BEGIN SELECT * FROM absent_table; END;",
    )?;
    let result = producer.recover();
    assert!(
        result.is_err(),
        "startup passed over a database failure: {result:?}"
    );
    assert_eq!(producer.form(&id)?.ok_or("form")?.state, FormState::Pending);
    drop(producer);
    std::fs::remove_file(&path)?;
    Ok(())
}

fn producer() -> Result<Fixture, Box<dyn std::error::Error>> {
    producer_on(grapt_store::EventStore::open_in_memory()?)
}

fn producer_on(mut store: grapt_store::EventStore) -> Result<Fixture, Box<dyn std::error::Error>> {
    FormService::initialize(&mut store)?;
    let inbox = TestGateway::start(store)?;
    let producer = FormProducer {
        hooks: None,
        gateway: inbox.gateway(),
        ids: Arc::new(OsRandomIds::seed()?),
        clock: Arc::new(SystemClock),
        hub: super::super::event_hub()?,
    };
    Ok(Fixture { producer, inbox })
}

fn request() -> Result<grapt_mcp::incoming::ServerRequest, Box<dyn std::error::Error>> {
    grapt_mcp::incoming::server_request(grapt_mcp::McpBounds::conservative()?,
        br#"{"jsonrpc":"2.0","id":"ask-name","method":"elicitation/create","params":{"message":"Name for the greeting","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}}"#)?
        .ok_or_else(|| "request missing".into())
}

#[tokio::test]
async fn durable_reply_and_cancel_resume_only_the_live_wait() -> TestResult {
    for cancel in [false, true] {
        let producer = producer()?;
        let mut live = producer.connect("/elicitation-witness", "greeter")?;
        let request = request()?;
        let mut wait = live.answer(&request, None);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait)
                .await
                .is_err()
        );
        let rows = producer.pending()?;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.info["sessionID"], "global");
        let event = producer.event()?;
        let outcome = if cancel {
            producer.cancel(event, row, 1)?
        } else {
            producer.answer(event, row, json!({"name":"Ada"}), 1)?
        };
        assert_eq!(outcome, grapt_types::CasOutcome::Applied);
        let answer = tokio::time::timeout(std::time::Duration::from_secs(1), wait).await??;
        assert_eq!(answer["action"], if cancel { "cancel" } else { "accept" });
        drop(live);
        assert!(!matches!(
            producer.form(&row.id)?.ok_or("form")?.state,
            FormState::Suspended(_)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn dropping_the_live_call_suspends_without_inventing_a_user_cancel() -> TestResult {
    let producer = producer()?;
    let mut live = producer.connect("/elicitation-witness", "greeter")?;
    let request = request()?;
    let mut wait = live.answer(&request, None);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait)
            .await
            .is_err()
    );
    drop(wait);
    drop(live);
    let rows = producer.pending()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        FormState::Suspended(FormSuspensionReason::Shutdown)
    );
    let event = producer.event()?;
    assert_eq!(
        producer.answer(event, &rows[0], json!({"name":"late"}), 2)?,
        grapt_types::CasOutcome::Applied
    );
    let replacement = producer.connect("/elicitation-witness", "greeter")?;
    assert_ne!(replacement.connection, rows[0].binding.connection);
    assert!(replacement.pending.is_none());
    Ok(())
}

#[tokio::test]
async fn url_consent_uses_global_ownership_and_distinct_content_free_actions() -> TestResult {
    let bounds = grapt_mcp::McpBounds::conservative()?;
    let frame = br#"{"jsonrpc":"2.0","id":"rpc-7","method":"elicitation/create","params":{"mode":"url","message":"Connect manually","url":"https://example.test/connect?private=token","elicitationId":"external-9"}}"#;
    let request = grapt_mcp::incoming::server_request(bounds, frame)?.ok_or("request")?;
    for decision in ["accept", "decline", "cancel"] {
        let producer = producer()?;
        let mut live = producer.connect("/elicitation-witness", "greeter")?;
        live.protocol("2025-11-25");
        let mut wait = live.answer(&request, None);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait)
                .await
                .is_err()
        );
        let row = producer
            .pending()?
            .into_iter()
            .next()
            .ok_or("pending URL form")?;
        assert!(row.binding.call.is_none());
        assert_ne!(row.binding.elicitation.as_str(), "external-9");
        assert_eq!(row.info["metadata"]["elicitationId"], "external-9");
        let event = producer.event()?;
        if decision == "cancel" {
            producer.cancel(event, &row, 1)?;
        } else {
            producer.answer(event, &row, json!({"decision":decision}), 1)?;
        }
        let answer = tokio::time::timeout(std::time::Duration::from_secs(1), wait).await??;
        assert_eq!(answer, json!({"action":decision}));
        let wire: Value = serde_json::from_slice(&request.result(bounds, answer)?)?;
        assert_eq!(wire["id"], "rpc-7");
        drop(live);
        assert!(!matches!(
            producer.form(&row.id)?.ok_or("form")?.state,
            FormState::Suspended(_)
        ));
    }
    let producer = producer()?;
    let mut live = producer.connect("/elicitation-witness", "greeter")?;
    live.protocol("2025-06-18");
    assert!(live.answer(&request, None).await.is_err());
    assert!(producer.pending()?.is_empty());
    let mut startup = producer.connect_startup("/elicitation-witness", "greeter")?;
    assert!(startup.answer(&request, None).await.is_err());
    assert!(producer.pending()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn empty_schema_waits_for_an_explicit_decision_instead_of_accepting() -> TestResult {
    let bounds = grapt_mcp::McpBounds::conservative()?;
    let frame = br#"{"jsonrpc":"2.0","id":"rpc-e","method":"elicitation/create","params":{"message":"Proceed?","requestedSchema":{"type":"object","properties":{}}}}"#;
    let request = grapt_mcp::incoming::server_request(bounds, frame)?.ok_or("request")?;
    for decision in ["accept", "decline", "cancel"] {
        let producer = producer()?;
        let mut live = producer.connect("/elicitation-witness", "greeter")?;
        let mut wait = live.answer(&request, None);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut wait)
                .await
                .is_err(),
            "an empty schema must not settle without the user"
        );
        let row = producer
            .pending()?
            .into_iter()
            .next()
            .ok_or("pending confirmation form")?;
        assert_eq!(row.info["fields"][0]["key"], "decision");
        let event = producer.event()?;
        if decision == "cancel" {
            producer.cancel(event, &row, 1)?;
        } else {
            producer.answer(event, &row, json!({"decision":decision}), 1)?;
        }
        let answer = tokio::time::timeout(std::time::Duration::from_secs(1), wait).await??;
        let expected = match decision {
            "accept" => json!({"action":"accept","content":{}}),
            other => json!({"action":other}),
        };
        assert_eq!(answer, expected);
        drop(live);
    }
    Ok(())
}
