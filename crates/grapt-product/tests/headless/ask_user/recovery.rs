//! What a service that ended between two commits owes the next one.
use super::*;
use grapt_session::inbox::{
    Inbox, PromoteScope, QuestionWake, SyntheticAdmitRequest, MAX_LOST_WAKES,
};
use grapt_store::form::{service::FormPresentation, FormService};
use grapt_store::{AggregateId, EventStore};
use grapt_types::{DeliveryMode, SessionId};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The store of the service that ended, as the writer of `session`.
fn offline<T>(
    root: &Path,
    session: &str,
    act: impl FnOnce(&mut Inbox, &SessionId) -> TestResult<T>,
) -> TestResult<T> {
    let mut store = EventStore::open(&root.join("database.sqlite3"), "recovery-fixture")?;
    let session: SessionId = session.parse()?;
    let aggregate = AggregateId::Session(session.clone());
    store.elect_writer(&aggregate)?;
    let mut inbox = Inbox::new(store)?;
    let done = act(&mut inbox, &session)?;
    inbox.store_mut().release_held_writer(&aggregate);
    Ok(done)
}

/// Give `session` the open question `id`, which its call waits for or not.
pub(super) fn plant(root: &Path, session: &str, id: &str, unattended: bool) -> TestResult {
    let mut metadata = serde_json::json!({"kind":"request_user_input"});
    if unattended {
        metadata["delivery"] = "async".into();
    }
    offline(root, session, |inbox, session| {
        FormService::create_presented_on(
            inbox.store_mut(),
            &format!("evt_planted_{id}").parse()?,
            &id.parse()?,
            session,
            FormPresentation {
                title: "Planted question",
                fields: &serde_json::json!([{"key":"color","type":"string","required":true}]),
                metadata: Some(&metadata),
            },
            0,
        )?;
        Ok(())
    })
}

/// Admit the wake that is due for `form` and take it, as a service does that
/// ends before the turn it took it for starts.
fn lose_a_wake(root: &Path, session: &str, form: &serde_json::Value, nth: u32) -> TestResult {
    let question = form["id"].as_str().ok_or("question id")?.parse()?;
    offline(root, session, |inbox, session| {
        let QuestionWake::Due(input) = inbox.question_wake(session, &question)? else {
            return Err("no wake is due".into());
        };
        let metadata = serde_json::json!({"kind":"question_result",
            "questionID":question.as_str()});
        let admitted = inbox.admit_question_wake(
            SyntheticAdmitRequest {
                event_id: &format!("evt_lost_wake_{nth}").parse()?,
                session,
                input: &input,
                text: "read the answer",
                description: None,
                metadata: Some(&metadata),
                delivery: DeliveryMode::Steer,
                resume: true,
                created_ms: 1,
            },
            &question,
        )?;
        assert!(admitted.is_some(), "the due wake was refused");
        let event: grapt_types::EventId = format!("evt_lost_promotion_{nth}").parse()?;
        let mut mint = || event.clone();
        let taken = inbox.promote_next(session, PromoteScope::SteerAtIdle, &mut mint, 1)?;
        assert_eq!(taken.map(|taken| taken.input), Some(input));
        Ok(())
    })
}

/// A pending input of `session` that takes an answer's name, as nothing admits
/// any more, and whose metadata is not what an answer's is.
fn plant_malformed(root: &Path, session: &str) -> TestResult {
    offline(root, session, |inbox, session| {
        inbox.admit_synthetic(SyntheticAdmitRequest {
            event_id: &"evt_plugin_notice".parse()?,
            session,
            input: &"msg_plugin_notice".parse()?,
            text: "a plugin's own notice",
            description: None,
            metadata: Some(&serde_json::json!({"kind":"question_record", "questionID":7})),
            delivery: DeliveryMode::Steer,
            resume: false,
            created_ms: 1,
        })?;
        Ok(())
    })?;
    let database = rusqlite::Connection::open(root.join("database.sqlite3"))?;
    let renamed = database.execute(
        "UPDATE session_pending SET id = 'msg_question_result_7' WHERE id = 'msg_plugin_notice'",
        [],
    )?;
    assert_eq!(renamed, 1);
    Ok(())
}

/// The service ends after it took the wake and before its turn started, more
/// than once. The answer still starts one turn, and a damaged row beside it
/// stops nothing.
#[test]
fn an_answer_whose_wake_was_lost_starts_one_turn_after_restart() -> TestResult {
    let _journey = process_journey_custody();
    let scripts = vec![ask(), Script::Success, Script::Success];
    let mut journey = Journey::start("lost-wake", scripts);
    let attachment = journey.attend();
    journey.prompt();
    journey.rests_at(2);
    let form = journey.question();
    let other = create(journey.address);
    drop(attachment);
    journey.child.stop_after_witness(&journey.root);
    plant_malformed(&journey.root, &other)?;
    record_answer(&journey.root, &journey.session, &form)?;
    for nth in 1..MAX_LOST_WAKES {
        lose_a_wake(&journey.root, &journey.session, &form, nth)?;
    }
    journey.child = spawn(&journey.root, journey.provider.address);
    journey.address = await_ready(&journey.root, &mut journey.child);
    journey.rests_at(3);
    assert_eq!(
        journey.appended(2, 3).matches("answered offline").count(),
        1
    );
    journey.restart();
    journey.rests_at(3);
    journey.finish();
    Ok(())
}
