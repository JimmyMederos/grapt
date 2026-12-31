use super::*;
use crate::execution::{begin, settle, Outcome};
use grapt_store::form::service::{FormPresentation, Settlement};
use grapt_store::form::{FormError, FormService};
use grapt_types::{CasOutcome, DeterministicAuthorities, ExecutionId};
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, thiserror::Error)]
enum SettleError {
    #[error(transparent)]
    Form(#[from] FormError),
    #[error(transparent)]
    Inbox(#[from] InboxError),
}

struct Fixture {
    inbox: Inbox,
    session: SessionId,
    clock: grapt_store::SystemClock,
    ids: grapt_store::OsRandomIds,
    events: usize,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let session: SessionId = "ses_question".parse()?;
        let (clock, ids) = (grapt_store::SystemClock, grapt_store::OsRandomIds::seed()?);
        let mut store = EventStore::open_in_memory()?;
        FormService::initialize(&mut store)?;
        let project = grapt_types::ProjectId::new("prj_question").ok_or("project")?;
        let seed = crate::SessionSeed::new(project, "/", "question")?
            .with_requested_id(session.clone())?;
        let authorities = DeterministicAuthorities::new(&clock, &ids);
        crate::create_session(&mut store, &authorities, &seed, &mut [])?;
        Ok(Self {
            inbox: Inbox::new(store)?,
            session,
            clock,
            ids,
            events: 0,
        })
    }

    fn event(&mut self) -> TestResult<EventId> {
        self.events += 1;
        Ok(format!("evt_fixture_{}", self.events).parse()?)
    }

    fn ask(&mut self, id: &str) -> TestResult<FormId> {
        let (event, form): (EventId, FormId) = (self.event()?, id.parse()?);
        FormService::create_presented_on(
            self.inbox.store_mut(),
            &event,
            &form,
            &self.session,
            FormPresentation {
                title: "Question",
                fields: &json!([{"key":"color","type":"string","required":true}]),
                metadata: Some(&json!({"delivery":"async"})),
            },
            1,
        )?;
        Ok(form)
    }

    /// Settle as the service does; an answer or decline leaves its record.
    fn settle(
        &mut self,
        question: &FormId,
        answer: Option<&str>,
        told: bool,
    ) -> TestResult<CasOutcome> {
        let (event, session) = (self.event()?, self.session.clone());
        let answer = answer.map(|color| json!({"color": color}));
        let settlement = Settlement {
            event: &event,
            form: question,
            session: &session,
            answer: answer.as_ref(),
            created_ms: 2,
        };
        let outcome =
            FormService::settle_and_tell_on(self.inbox.store_mut(), settlement, |tx, held| {
                if told {
                    Inbox::record_question_within(tx, held, &session, question, "answer", 2)?;
                }
                Ok::<_, SettleError>(())
            })?;
        Ok(outcome)
    }

    fn run(&mut self, name: &str, outcome: Option<Outcome>) -> TestResult {
        let authorities = DeterministicAuthorities::new(&self.clock, &self.ids);
        let run = ExecutionId::new(format!("exe_{name}")).ok_or("execution")?;
        let store = self.inbox.store_mut();
        match outcome {
            None => begin(store, &authorities, &self.session, &run)?,
            Some(end) => settle(store, &authorities, &self.session, &run, end)?,
        };
        Ok(())
    }

    fn wake(&mut self, question: &FormId) -> Result<bool, InboxError> {
        let unused = question_wake_input(question)?;
        let admitted = self.inbox.admit_question_wake(
            SyntheticAdmitRequest {
                event_id: &identity("evt_unused", question)?,
                session: &self.session.clone(),
                input: &unused,
                text: "read the answer",
                description: None,
                metadata: None,
                delivery: DeliveryMode::Steer,
                resume: true,
                created_ms: 3,
            },
            question,
        )?;
        Ok(admitted.is_some())
    }

    fn promote(&mut self) -> TestResult {
        let session = self.session.clone();
        while !self.records()?.is_empty() {
            let event = self.event()?;
            let mut mint = || event.clone();
            self.inbox
                .promote_next(&session, PromoteScope::Steer, &mut mint, 4)?;
        }
        Ok(())
    }

    fn records(&self) -> TestResult<Vec<String>> {
        let pending = self.inbox.pending_inputs(&self.session)?;
        Ok(pending
            .into_iter()
            .map(|row| row.input.to_string())
            .collect())
    }
}

#[test]
fn an_answer_and_a_withdrawal_have_one_winner_and_at_most_one_record() -> TestResult {
    let mut fixture = Fixture::new()?;
    let (answered, withdrawn) = (fixture.ask("frm_answered")?, fixture.ask("frm_withdrawn")?);
    assert_eq!(
        fixture.settle(&answered, Some("Red"), true)?,
        CasOutcome::Applied
    );
    // The withdrawal, and a second client's answer, come too late.
    for late in [None, Some("Blue")] {
        assert_eq!(
            fixture.settle(&answered, late, true)?,
            CasOutcome::AlreadyTerminal
        );
    }
    assert_eq!(
        fixture.settle(&withdrawn, None, false)?,
        CasOutcome::Applied
    );
    assert_eq!(
        fixture.settle(&withdrawn, Some("Red"), true)?,
        CasOutcome::AlreadyTerminal
    );
    assert_eq!(fixture.records()?, ["msg_question_result_frm_answered"]);
    Ok(())
}

#[test]
fn another_sessions_question_is_not_settled() -> TestResult {
    let mut fixture = Fixture::new()?;
    let question = fixture.ask("frm_parent")?;
    let owner = std::mem::replace(&mut fixture.session, "ses_fork".parse()?);
    assert_eq!(
        fixture.settle(&question, Some("Red"), true)?,
        CasOutcome::NotLive
    );
    fixture.session = owner;
    assert_eq!(
        fixture.settle(&question, Some("Red"), true)?,
        CasOutcome::Applied
    );
    Ok(())
}

#[test]
fn a_record_that_cannot_be_kept_leaves_the_question_open() -> TestResult {
    let mut fixture = Fixture::new()?;
    let question = fixture.ask("frm_refused")?;
    let (event, session) = (fixture.event()?, fixture.session.clone());
    let answer = json!({"color":"Red"});
    let settlement = Settlement {
        event: &event,
        form: &question,
        session: &session,
        answer: Some(&answer),
        created_ms: 2,
    };
    let refused =
        FormService::settle_and_tell_on(fixture.inbox.store_mut(), settlement, |tx, held| {
            // An empty record is refused by its admission.
            Inbox::record_question_within(tx, held, &session, &question, "", 2)?;
            Ok::<_, SettleError>(())
        });
    assert!(matches!(refused, Err(SettleError::Inbox(_))));
    assert_eq!(
        fixture.settle(&question, Some("Red"), true)?,
        CasOutcome::Applied
    );
    Ok(())
}

#[test]
fn an_answer_wakes_its_idle_session_once_unless_a_turn_read_it() -> TestResult {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    for (name, end) in [
        ("ok", Some(Outcome::Succeeded)),
        ("failed", Some(Outcome::Failed)),
        ("lost", None),
    ] {
        fixture.run(name, None)?;
        if end.is_some() {
            fixture.run(name, end)?;
        }
        let question = fixture.ask(&format!("frm_{name}"))?;
        fixture.settle(&question, Some("Red"), true)?;
        let owed = [(session.clone(), question.clone())];
        assert_eq!(fixture.inbox.unread_questions()?, owed);
        assert!(fixture.wake(&question)?, "{name}");
        // Until its turn takes it, a lost service's wake is driven again.
        assert!(fixture.wake(&question)?, "{name}");
        assert_eq!(fixture.records()?.len(), 2, "{name}: a second wake");
        fixture.promote()?;
        assert!(!fixture.wake(&question)?, "{name}: woken twice");
        assert!(fixture.inbox.unread_questions()?.is_empty());
    }
    let read = fixture.ask("frm_read")?;
    fixture.settle(&read, Some("Red"), true)?;
    fixture.promote()?;
    assert_eq!(
        fixture.inbox.question_wake(&session, &read)?,
        QuestionWake::Settled
    );
    assert!(!fixture.wake(&read)?);
    Ok(())
}

#[test]
fn an_answer_lifts_an_earlier_stop_and_a_later_stop_holds_it() -> TestResult {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    let question = fixture.ask("frm_stopped")?;
    fixture.inbox.hold_native_mail_wakes(&session, 1)?;
    fixture.settle(&question, Some("Red"), true)?;
    assert_eq!(fixture.inbox.native_mail_hold(&session)?, None);
    fixture.inbox.hold_native_mail_wakes(&session, 3)?;
    assert!(matches!(
        fixture.wake(&question),
        Err(InboxError::NativeWakeHeld)
    ));
    Ok(())
}
