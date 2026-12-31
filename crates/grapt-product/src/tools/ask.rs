//! Question and answer shapes for user-input requests.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
//! Modified by Grapt: bounded multi-select questions, session forms and live approvers.
//!
//! A Session's own turn does not wait for its user: the call returns the
//! question's id at once, and [`crate::questions`] owns the question from then
//! on. A call nothing could deliver a later answer to (a helper agent's or
//! code's) waits instead, and its question ends with it. So does one of a client
//! that settles every question before its turn ends.
use super::*;
use crate::questions::{self, Ending};
use grapt_store::form::{
    catalog::{form_by_id, outlives_its_call, FormState, ASYNC_DELIVERY},
    service::FormPresentation,
    FormService,
};
use grapt_types::{CasOutcome, FormId};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) use grapt_extensions::tool_names::ASK_TOOL as TOOL;
pub(super) const DESCRIPTION: &str = "Ask the user 1–4 questions without waiting. Each needs 2–4 labelled options; free-text Other is always available; multi_select permits several answers. Returns pending and a question_id at once: go on with independent work, then end your turn. Never poll: the answer reaches you at your next step or wakes you. Call with only withdraw=question_id to drop an open question. A helper agent waits for the answer instead. no_user_available: assume sensibly or explain what is blocked; do not ask again.";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    #[serde(default)]
    questions: Vec<Question>,
    #[serde(default)]
    withdraw: Option<String>,
}

/// What one call asks for, checked before it is authorized.
#[derive(Debug, Clone)]
pub(super) enum Request {
    Ask(Questions),
    Withdraw(FormId),
}

#[derive(Debug, Clone)]
pub(super) struct Questions(Vec<Question>);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    id: String,
    header: String,
    question: String,
    options: Vec<Choice>,
    #[serde(default)]
    multi_select: bool,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    label: String,
    description: String,
}

impl ToolArguments for Arguments {
    const TOOL_NAME: &'static str = TOOL;
    fn provider_schema() -> String {
        json!({"type":"object","additionalProperties":false,"properties":{
            "withdraw":{"type":"string","description":"The question_id of an open question to withdraw. Omit questions."},
            "questions":{"type":"array","minItems":1,"maxItems":4,"items":{
                "type":"object","additionalProperties":false,"required":["id","header","question","options"],"properties":{
                    "id":{"type":"string","minLength":1,"maxLength":64},
                    "header":{"type":"string","minLength":1,"maxLength":80},
                    "question":{"type":"string","minLength":1,"maxLength":2048},
                    "multi_select":{"type":"boolean"},
                    "options":{"type":"array","minItems":2,"maxItems":4,"items":{
                        "type":"object","additionalProperties":false,"required":["label","description"],"properties":{
                            "label":{"type":"string","minLength":1,"maxLength":128},
                            "description":{"type":"string","maxLength":512}
                        }
                    }}
                }
            }}
        }}).to_string()
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, QuestionError> {
    let args: Arguments = decode_tool_input(input)?;
    let effect = |request| PreparedEffect {
        target: EffectTarget::Ask(request),
        capability: invoke_capability(root),
        action: TOOL.into(),
        resource: "user questions".into(),
    };
    if let Some(id) = args.withdraw {
        if !args.questions.is_empty() {
            return Err(QuestionError::AskedAndWithdrawn);
        }
        let id = id.parse().map_err(|_| QuestionError::Unknown(id))?;
        return Ok(effect(Request::Withdraw(id)));
    }
    let bounded = |text: &str, limit| !text.trim().is_empty() && text.len() <= limit;
    let mut ids = BTreeSet::new();
    if !(1..=4).contains(&args.questions.len())
        || args.questions.iter().any(|q| {
            let mut labels = BTreeSet::new();
            !bounded(&q.id, 64)
                || !ids.insert(q.id.as_str())
                || !bounded(&q.header, 80)
                || !bounded(&q.question, 2048)
                || !(2..=4).contains(&q.options.len())
                || q.options.iter().any(|o| {
                    !bounded(&o.label, 128)
                        || o.description.len() > 512
                        || !labels.insert(o.label.as_str())
                })
        })
    {
        return Err(QuestionError::Bounds);
    }
    Ok(effect(Request::Ask(Questions(args.questions))))
}

impl Questions {
    fn fields(&self) -> Value {
        Value::Array(self.0.iter().map(|q| {
            let mut field = json!({
                "key":q.id,"title":q.header,"description":q.question,
                "type":if q.multi_select { "multiselect" } else { "string" },
                "required":true,"custom":true,
                "options":q.options.iter().map(|o| json!({"value":o.label,"label":o.label,"description":o.description})).collect::<Vec<_>>()
            });
            if q.multi_select {
                field["minItems"] = json!(1);
                field["maxItems"] = json!(16);
            } else {
                field["minLength"] = json!(1);
                field["maxLength"] = json!(4096);
            }
            field
        }).collect())
    }

    fn answered(&self, content: Value) -> Result<Value, QuestionError> {
        let content = content.as_object().ok_or(QuestionError::NotObject)?;
        if content.len() != self.0.len() {
            return Err(QuestionError::WrongAnswerCount);
        }
        let mut answers = serde_json::Map::new();
        for q in &self.0 {
            let value = content.get(&q.id).ok_or(QuestionError::AnswerAbsent)?;
            let values = if q.multi_select {
                value
                    .as_array()
                    .filter(|v| !v.is_empty() && v.len() <= 128)
                    .ok_or(QuestionError::SelectionCount)?
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .ok_or(QuestionError::NonTextSelection)
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                vec![value
                    .as_str()
                    .ok_or(QuestionError::NonTextAnswer)?
                    .to_owned()]
            };
            answers.insert(q.id.clone(), json!({"answers":values}));
        }
        Ok(json!({"status":"answered","answers":answers}))
    }
}

fn outcome(status: &str, message: &str) -> Value {
    json!({"status":status,"message":message,"answers":{}})
}

pub(super) struct Owner {
    session: SessionId,
    feedback: Option<crate::session_status::RetryFeedback>,
    approvals: grapt_api::ApprovalWatch,
    waiting: Arc<crate::human_input::Waits>,
    /// Whether the Session is told the answer after the call has returned.
    pub(super) told_later: bool,
}

impl ProjectToolExecutor {
    pub(super) fn question_owner(&self) -> Owner {
        Owner {
            session: self.scope.session.clone(),
            feedback: self.state_feedback.clone(),
            approvals: self.approvals.clone(),
            waiting: Arc::clone(&self.decision_waits),
            told_later: false,
        }
    }
}

type Producer = grapt_extensions::mcp::elicitation::FormProducer<crate::mcp_events::HubEvents>;

pub(super) async fn run(
    producer: Producer,
    owner: Owner,
    request: Request,
    hooks: Option<&crate::hooks::HookRuntime>,
    call: &ToolCallId,
) -> Result<Vec<u8>, QuestionError> {
    let Owner {
        session,
        feedback,
        mut approvals,
        waiting,
        told_later,
    } = owner;
    let session = &session;
    let encode = |v: Value| serde_json::to_vec(&v).map_err(QuestionError::Json);
    let args = match request {
        Request::Ask(args) => args,
        Request::Withdraw(id) => return encode(withdraw(&producer, session, id).await?),
    };
    if !approvals.available()? {
        return encode(outcome("no_user_available", "No user available. Continue with a reasonable assumption or explain the blocker; do not ask again through this tool."));
    }
    // A client that follows the turn only to its end must settle it within.
    let told_later = told_later && !approvals.questions_wait()?;
    let mut live = crate::application::read_projection::blocking(|| {
        LiveQuestion::create(producer, session, &args, call, told_later)
    })?;
    let _wait = match told_later {
        true => None,
        false => Some(
            decision_wait::DecisionWait::begin(&waiting, crate::human_input::Kind::Question)?
                .with_feedback(feedback),
        ),
    };
    // Share the Session observer used after ordinary durable form creation.
    if let Some(hooks) = hooks {
        if let Err(error) = hooks.waiting_for_input(session, Some((TOOL, call))).await {
            crate::diagnostics::report(format!(
                "question notification failed in {session}: {error}"
            ));
        }
    }
    if told_later {
        return encode(json!({"status":"pending", "question_id":live.id.as_str(),
            "message":"The user was asked. Continue independent work; when none is left, say what is pending and end your turn. The answer is delivered to you, so do not poll, sleep or ask again. If the question stops mattering, withdraw it. If the user stops the session, it is withdrawn unanswered."}));
    }
    loop {
        // A committed answer wins against a disconnect, as permission replies do.
        let state = live.state().await?;
        match state {
            FormState::Answered(answer) => {
                live.pending = false;
                return encode(args.answered(answer)?);
            }
            FormState::Cancelled => {
                live.pending = false;
                return encode(outcome("declined", "The user declined to answer."));
            }
            FormState::Suspended(_) => return Err(QuestionError::WaiterLost),
            FormState::Pending => {}
        }
        if !approvals.available()? {
            let retired = tokio::task::spawn_blocking(move || live.retire())
                .await
                .map_err(QuestionError::RetirementTask)??;
            match retired {
                Some(FormState::Answered(answer)) => return encode(args.answered(answer)?),
                Some(FormState::Cancelled) => {
                    return encode(outcome("declined", "The user declined to answer."))
                }
                _ => {}
            }
            return encode(outcome(
                "no_user_available",
                "The user disconnected before answering. No answer was consumed.",
            ));
        }
        tokio::select! {
            lost = approvals.unavailable() => { lost?; }
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

/// Withdraw a question of this Session's that no longer matters. An answer that
/// came first stands, and is delivered as if nobody had tried.
async fn withdraw(
    producer: &Producer,
    session: &SessionId,
    id: FormId,
) -> Result<Value, QuestionError> {
    let hub = Arc::clone(producer.events.hub());
    let created = producer.clock.now().as_millis();
    let (owner, question) = (session.clone(), id.clone());
    let outcome = producer
        .gateway
        .exclusive(move |inbox| {
            let form = form_by_id(inbox.store(), &owner, &question)?
                .filter(|form| outlives_its_call(&form.info));
            let Some(form) = form else {
                return Ok(CasOutcome::NotLive);
            };
            let asked = (&owner, &question, &form.info);
            questions::end_on(inbox, &hub, asked, Ending::Withdrawn, created)
                .map_err(QuestionError::from)
        })
        .await??;
    let (status, message) = match outcome {
        CasOutcome::Applied => ("withdrawn", "The question was withdrawn unanswered."),
        CasOutcome::AlreadyTerminal => (
            "already_settled",
            "The question was settled before it could be withdrawn; nothing changed. If the user answered or declined it, that is delivered to you once, on its own.",
        ),
        CasOutcome::NotLive => return Err(QuestionError::Unknown(id.to_string())),
    };
    Ok(json!({"status":status, "question_id":id.as_str(), "message":message}))
}

struct LiveQuestion {
    producer: Producer,
    session: SessionId,
    id: FormId,
    pending: bool,
}
impl LiveQuestion {
    fn event(&self) -> Result<EventId, QuestionError> {
        format!("evt_{}", self.producer.ids.mint().as_str())
            .parse()
            .map_err(QuestionError::EventId)
    }
    fn create(
        producer: Producer,
        session: &SessionId,
        args: &Questions,
        call: &ToolCallId,
        told_later: bool,
    ) -> Result<Self, QuestionError> {
        let id = format!("frm_{}", producer.ids.mint().as_str())
            .parse()
            .map_err(QuestionError::FormId)?;
        let mut live = Self {
            producer,
            session: session.clone(),
            id,
            pending: false,
        };
        let fields = args.fields();
        serde_json::from_value::<grapt_api::wire::FormFieldsDto>(fields.clone())
            .map_err(QuestionError::FieldEncoding)?;
        if let Some(error) = grapt_store::form::answer::validate_fields(&fields) {
            return Err(QuestionError::Fields(error));
        }
        let mut metadata = json!({"kind":TOOL,"callID":call.as_str()});
        if told_later {
            metadata["delivery"] = json!(ASYNC_DELIVERY);
        }
        let event = live.event()?;
        let form = live.id.clone();
        let session = session.clone();
        let hub = Arc::clone(live.producer.events.hub());
        let created = live.producer.clock.now().as_millis();
        live.producer.gateway.exclusive_blocking(move |inbox| {
            let pending = grapt_store::form::catalog::pending_forms(inbox.store())?;
            if pending.len() >= grapt_store::form::catalog::MAX_FORM_CATALOG_ROWS {
                return Err(QuestionError::PendingFormCapacity);
            }
            let open = pending
                .iter()
                .filter(|form| form.session == session && outlives_its_call(&form.info));
            if told_later && open.count() >= questions::MAX_OPEN {
                return Err(QuestionError::TooManyOpen);
            }
            FormService::create_presented_on(
                inbox.store_mut(),
                &event,
                &form,
                &session,
                FormPresentation {
                    title: "The assistant is asking",
                    fields: &fields,
                    metadata: Some(&metadata),
                },
                created,
            )?;
            crate::application::input_events::publish_id(inbox, &hub, &session, &event);
            Ok::<_, QuestionError>(())
        })??;
        // One told later is not this call's to retire.
        live.pending = !told_later;
        Ok(live)
    }
    async fn state(&self) -> Result<FormState, QuestionError> {
        let session = self.session.clone();
        let form = self.id.clone();
        crate::application::read_projection::on_inbox_writer(&self.producer.gateway, move |inbox| {
            form_by_id(inbox.store(), &session, &form)?
                .map(|form| form.state)
                .ok_or(QuestionError::Disappeared)
        })
        .await
    }

    fn retire(&mut self) -> Result<Option<FormState>, QuestionError> {
        if !self.pending {
            return Ok(None);
        }
        let event = self.event()?;
        let form = self.id.clone();
        let session = self.session.clone();
        let hub = Arc::clone(self.producer.events.hub());
        let created = self.producer.clock.now().as_millis();
        let result = self.producer.gateway.exclusive_blocking(move |inbox| {
            let outcome = FormService::cancel_on(inbox.store_mut(), &event, &form, created)?;
            if outcome == grapt_types::CasOutcome::Applied {
                crate::application::input_events::publish_id(inbox, &hub, &session, &event);
                return Ok(None);
            }
            form_by_id(inbox.store(), &session, &form)?
                .map(|form| Some(form.state))
                .ok_or(QuestionError::DisappearedDuringSettlement)
        })??;
        self.pending = false;
        Ok(result)
    }
}
impl Drop for LiveQuestion {
    fn drop(&mut self) {
        if let Err(error) = crate::application::read_projection::blocking(|| self.retire()) {
            self.producer
                .events
                .hub()
                .invalidate_session_because(&self.session, "question retirement failed");
            crate::diagnostics::report(format!("question retirement failed: {error}"));
        }
    }
}

/// Retire lost waiters through the form owner; their audit stays settled and bounded.
/// A question nobody waits for lost nothing: it stays open.
///
/// A form that cannot be read or retired is skipped and returned as a warning,
/// so one bad form cannot stop the server from starting. A database failure
/// still fails recovery.
pub(crate) fn recover(
    store: &mut grapt_store::EventStore,
    ids: &dyn IdAuthority,
    clock: &dyn ClockAuthority,
) -> Result<Vec<String>, QuestionError> {
    let recoverable = grapt_store::form::catalog::pending_forms_for_recovery(store)?;
    let mut warnings: Vec<String> = recoverable
        .skipped
        .iter()
        .map(ToString::to_string)
        .collect();
    for row in recoverable.forms {
        let question = row.info["metadata"]["kind"].as_str() == Some(TOOL);
        // An MCP server's request is lost with the process that carried it.
        if outlives_its_call(&row.info)
            || !question && !grapt_extensions::mcp::elicitation::is_elicitation(&row.info)
        {
            continue;
        }
        match retire_lost(store, ids, clock, &row) {
            Ok(()) => {}
            Err(error) if error.is_storage_failure() => return Err(error.into()),
            Err(error) => warnings.push(format!(
                "form {} in session {}: {error}",
                row.id, row.session
            )),
        }
    }
    Ok(warnings)
}

fn retire_lost(
    store: &mut grapt_store::EventStore,
    ids: &dyn IdAuthority,
    clock: &dyn ClockAuthority,
    row: &grapt_store::form::catalog::PendingForm,
) -> Result<(), LostQuestionError> {
    let event: EventId = format!("evt_{}", ids.mint().as_str())
        .parse()
        .map_err(LostQuestionError::Identity)?;
    let aggregate = grapt_store::AggregateId::Session(row.session.clone());
    store
        .elect_writer(&aggregate)
        .map_err(LostQuestionError::Write)?;
    let result = FormService::cancel_on(store, &event, &row.id, clock.now().as_millis());
    store.release_held_writer(&aggregate);
    result.map(|_| ()).map_err(LostQuestionError::Form)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum QuestionError {
    #[error("provide 1–4 questions with unique ids, headers and text, each with 2–4 distinct labelled options within the published bounds")]
    Bounds,
    #[error("give either questions to ask or withdraw, not both")]
    AskedAndWithdrawn,
    #[error("this session has no question {0:?} to withdraw; use the question_id a pending question returned")]
    Unknown(String),
    #[error("this session already has {} open questions; withdraw one that no longer matters, or end your turn until the user answers", questions::MAX_OPEN)]
    TooManyOpen,
    #[error("{0}")]
    Settlement(#[from] questions::QuestionStoreError),
    #[error("question answer is not an object")]
    NotObject,
    #[error("question answer fields differ")]
    WrongAnswerCount,
    #[error("question answer absent")]
    AnswerAbsent,
    #[error("question selections absent or exceed bound")]
    SelectionCount,
    #[error("non-text question selection")]
    NonTextSelection,
    #[error("question answer is not text")]
    NonTextAnswer,
    #[error("question lost its live waiter; no answer consumed")]
    WaiterLost,
    #[error("pending form bound exhausted")]
    PendingFormCapacity,
    #[error("live question disappeared")]
    Disappeared,
    #[error("question disappeared during settlement")]
    DisappearedDuringSettlement,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Approval(#[from] grapt_api::SseError),
    #[error("{0}")]
    Wait(#[from] crate::human_input::WaitCountError),
    #[error("question retirement task failed: {0}")]
    RetirementTask(#[source] tokio::task::JoinError),
    #[error("question event identity")]
    EventId(#[source] grapt_types::IdError),
    #[error("question form identity")]
    FormId(#[source] grapt_types::IdError),
    #[error("question field encoding refused before creation: {0}")]
    FieldEncoding(#[source] serde_json::Error),
    #[error("{0}")]
    Fields(String),
    #[error("{0}")]
    Catalog(#[from] grapt_store::form::catalog::FormCatalogError),
    #[error("{0}")]
    Form(#[from] grapt_store::form::FormError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Writer(#[from] crate::application::read_projection::InboxDispatchError),
    #[error("{0}")]
    Recovery(#[from] LostQuestionError),
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use crate::application::test_readers::HeldReaders;

    #[tokio::test]
    async fn question_observes_committed_answer_with_every_reader_held(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let store = grapt_store::EventStore::open(
            &root.path().join("question.sqlite3"),
            "question-fixture",
        )?;
        let pool = store.read_pool()?.ok_or("reader pool")?;
        let (app, _driver) = crate::application::test_provider::open(
            root.path(),
            store,
            &crate::production::tests::projection_target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?;
        let session = app.create_session_record(&grapt_session::SessionSeed::new(
            ProjectId::new("prj_question").ok_or("project")?,
            root.path().to_str().ok_or("fixture path")?.to_owned(),
            "question fixture",
        )?)?;
        let producer = grapt_extensions::mcp::elicitation::FormProducer {
            gateway: app.inbox_gateway(),
            events: crate::mcp_events::HubEvents::location(Arc::clone(&app.hub)),
            ids: Arc::clone(&app.ids),
            clock: Arc::clone(&app.clock),
        };
        let asked: Arguments = serde_json::from_value(json!({"questions": [{
            "id":"choice","header":"Choice","question":"Choose one.",
            "options":[{"label":"first","description":"First choice"},{"label":"second","description":"Second choice"}]
        }]}))?;
        let args = Questions(asked.questions);
        let call = ToolCallId::new("call_question").ok_or("tool call")?;
        let held = HeldReaders::new(pool)?;
        let mut live = LiveQuestion::create(producer, &session, &args, &call, false)?;
        assert!(matches!(
            crate::form::state(&app, session.clone(), live.id.clone()).await,
            Err(grapt_api::wire::FormLookupApplicationError::Unavailable)
        ));
        let answer = json!({"choice":"first"});
        let request = crate::application::decode(json!({"answer":answer}))?;
        crate::form::reply(&app, session, live.id.clone(), request)
            .map_err(|error| format!("question reply refused: {error:?}"))?;
        let state = tokio::time::timeout(Duration::from_secs(2), live.state()).await??;
        assert!(matches!(state, FormState::Answered(value) if value == answer));
        live.pending = false;
        drop(held);
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LostQuestionError {
    #[error("question recovery identity")]
    Identity(#[source] grapt_types::IdError),
    #[error("{0}")]
    Write(#[source] grapt_store::WriteError),
    #[error("{0}")]
    Form(#[source] grapt_store::form::FormError),
}

impl LostQuestionError {
    fn is_storage_failure(&self) -> bool {
        match self {
            Self::Identity(_) => false,
            Self::Write(error) => error.is_storage_failure(),
            Self::Form(error) => error.is_storage_failure(),
        }
    }
}
