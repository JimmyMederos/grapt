//! The questions a Session has open and does not wait for.
//!
//! Each is a durable form, not a call: it outlives the call, the turn and the
//! process that asked it, and only its form's one settlement ends it. An answer
//! or a decline commits with the record its Session reads, so what the user
//! said is told exactly once whoever settles it, however many try. A withdrawal
//! tells the Session nothing: its own call, or its user's stop, already did.
use grapt_api::DogfoodEventHub;
use grapt_session::inbox::{AdmitOutcome, Inbox, InboxError, LentInbox};
use grapt_store::form::catalog::{
    outlives_its_call, pending_forms_for, FormCatalogError, PendingForm,
};
use grapt_store::form::service::Settlement;
use grapt_store::form::{FormError, FormService};
use grapt_types::{CasOutcome, EventId, FormId, SessionId};
use serde_json::{json, Value};

use crate::application::input_events;

/// How many questions one Session may leave open.
pub(crate) const MAX_OPEN: usize = 8;

/// What ends a question.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Ending<'a> {
    Answered(&'a Value),
    Declined,
    /// By the Session that asked it, by a stop, or because its call was undone.
    Withdrawn,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum QuestionStoreError {
    #[error("{0}")]
    Form(#[from] FormError),
    #[error("{0}")]
    Inbox(#[from] InboxError),
    #[error("{0}")]
    Catalog(#[from] FormCatalogError),
    #[error("question settlement identity")]
    Identity(#[source] grapt_types::IdError),
    #[error("question origin: {0}")]
    Origin(#[from] rusqlite::Error),
}

/// The questions `session` has open and does not wait for, newest first.
pub(crate) fn open_on(
    inbox: &LentInbox<'_>,
    session: &SessionId,
) -> Result<Vec<PendingForm>, FormCatalogError> {
    let mut forms = pending_forms_for(inbox.store(), Some(session))?;
    forms.retain(|form| outlives_its_call(&form.info));
    Ok(forms)
}

/// End `question` of `session`, on the writer. `info` is its creation record.
pub(crate) fn end_on(
    inbox: &mut LentInbox<'_>,
    hub: &DogfoodEventHub,
    (session, question, info): (&SessionId, &FormId, &Value),
    ending: Ending<'_>,
    created_ms: i64,
) -> Result<CasOutcome, QuestionStoreError> {
    let event: EventId = format!("evt_question_settled_{}", question.as_str())
        .parse()
        .map_err(QuestionStoreError::Identity)?;
    let (answer, text) = match ending {
        Ending::Answered(answer) => (Some(answer), Some(answered(question, info, answer))),
        Ending::Declined => (None, Some(declined(question, info))),
        Ending::Withdrawn => (None, None),
    };
    let settlement = Settlement {
        event: &event,
        form: question,
        session,
        answer,
        created_ms,
    };
    let mut recorded = None;
    let outcome = FormService::settle_and_tell_on(inbox.store_mut(), settlement, |tx, held| {
        if let Some(text) = &text {
            let admitted =
                Inbox::record_question_within(tx, held, session, question, text, created_ms)?;
            if let AdmitOutcome::Admitted { seq, .. } = admitted {
                recorded = Some(seq);
            }
        }
        Ok::<_, QuestionStoreError>(())
    })?;
    if outcome == CasOutcome::Applied {
        input_events::publish_id(inbox, hub, session, &event);
        if let Some(seq) = recorded {
            input_events::publish(inbox, hub, session, seq);
        }
    }
    Ok(outcome)
}

/// Withdraw the questions `session` has open: all of them, or only those it
/// asked after `since`.
pub(crate) fn withdraw_open_on(
    inbox: &mut LentInbox<'_>,
    hub: &DogfoodEventHub,
    session: &SessionId,
    since: Option<u64>,
    created_ms: i64,
) -> Result<(), QuestionStoreError> {
    for form in open_on(inbox, session)? {
        if let Some(since) = since {
            if asked_at(inbox, session, &form.id)? <= since {
                continue;
            }
        }
        let question = (session, &form.id, &form.info);
        end_on(inbox, hub, question, Ending::Withdrawn, created_ms)?;
    }
    Ok(())
}

fn asked_at(
    inbox: &LentInbox<'_>,
    session: &SessionId,
    question: &FormId,
) -> Result<u64, QuestionStoreError> {
    let seq: i64 = inbox.store().connection().query_row(
        "SELECT seq FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND type = 'form.created.1'
           AND CASE WHEN json_valid(data) THEN json_extract(data, '$.form.id') END = ?2",
        [session.as_str(), question.as_str()],
        |row| row.get(0),
    )?;
    Ok(seq.unsigned_abs())
}

/// Each question's words, which the Session may no longer have in its context,
/// and `answer` to it.
fn told(info: &Value, answer: Option<&Value>) -> Value {
    let mut told = serde_json::Map::new();
    for field in info["fields"].as_array().into_iter().flatten() {
        let Some(key) = field["key"].as_str() else {
            continue;
        };
        let mut row = json!({"question": field["description"]});
        match answer.and_then(|answer| answer.get(key)) {
            Some(Value::Array(several)) => row["answers"] = json!(several),
            Some(one) => row["answers"] = json!([one]),
            None => {}
        }
        told.insert(key.to_owned(), row);
    }
    Value::Object(told)
}

fn answered(question: &FormId, info: &Value, answer: &Value) -> String {
    let result = json!({"status":"answered", "question_id":question.as_str(),
        "answers":told(info, Some(answer))});
    format!(
        "The user answered your question {}.\n{result}",
        question.as_str()
    )
}

fn declined(question: &FormId, info: &Value) -> String {
    let result = json!({"status":"declined", "question_id":question.as_str(),
        "questions":told(info, None)});
    format!(
        "The user declined to answer your question {}. Do not ask it again; go on with a reasonable assumption and state it, or explain what is blocked.\n{result}",
        question.as_str()
    )
}
