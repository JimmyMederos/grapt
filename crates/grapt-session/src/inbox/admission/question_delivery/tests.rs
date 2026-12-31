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

    fn standing(&self, question: &FormId) -> Result<QuestionWake, InboxError> {
        self.inbox.question_wake(&self.session, question)
    }

    /// Admit the wake that is due, as the service does; `false` if none is.
    fn wake(&mut self, question: &FormId) -> Result<bool, InboxError> {
        let input = match self.standing(question)? {
            QuestionWake::Due(input) => input,
            QuestionWake::Settled | QuestionWake::Waits => return Ok(false),
        };
        let metadata = json!({"kind":"question_result", "questionID":question.as_str()});
        let admitted = self.inbox.admit_question_wake(
            SyntheticAdmitRequest {
                event_id: &identity("evt_unused_", question)?,
                session: &self.session.clone(),
                input: &input,
                text: "read the answer",
                description: None,
                metadata: Some(&metadata),
                delivery: DeliveryMode::Steer,
                resume: true,
                created_ms: 3,
            },
            question,
        )?;
        Ok(admitted.is_some())
    }

    fn take(&mut self, scope: PromoteScope) -> TestResult<Option<String>> {
        let (session, event) = (self.session.clone(), self.event()?);
        let mut mint = || event.clone();
        let taken = self.inbox.promote_next(&session, scope, &mut mint, 4)?;
        Ok(taken.map(|taken| taken.input.to_string()))
    }

    /// Give everything that waits to a turn.
    fn promote(&mut self) -> TestResult {
        self.take(PromoteScope::SteerAtIdle)?;
        while self.take(PromoteScope::Steer)?.is_some() {}
        Ok(())
    }

    /// Admit `input` as anyone but the owner of questions does.
    fn send(
        &mut self,
        input: &str,
        metadata: Option<&Value>,
    ) -> TestResult<Result<(), InboxError>> {
        let (event, session) = (self.event()?, self.session.clone());
        let sent = self.inbox.admit_synthetic(SyntheticAdmitRequest {
            event_id: &event,
            session: &session,
            input: &input.parse()?,
            text: "sent",
            description: None,
            metadata,
            delivery: DeliveryMode::Steer,
            resume: true,
            created_ms: 3,
        });
        Ok(sent.map(|_| ()))
    }

    fn prompt(&mut self, input: &str) -> TestResult<Result<(), InboxError>> {
        let (event, session) = (self.event()?, self.session.clone());
        let sent = self.inbox.admit(AdmitRequest {
            event_id: &event,
            session: &session,
            input: &input.parse()?,
            text: "prompt",
            delivery: DeliveryMode::Steer,
            resume: true,
            created_ms: 3,
        });
        Ok(sent.map(|_| ()))
    }

    fn unread(&self) -> TestResult<Vec<(SessionId, FormId)>> {
        let page = self.inbox.unread_answers(None)?;
        assert_eq!((page.skipped.len(), page.next), (0, None));
        Ok(page.questions)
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
        assert_eq!(fixture.unread()?, owed);
        assert!(fixture.wake(&question)?, "{name}");
        // Until its turn takes it, a lost service's wake is driven again.
        assert!(fixture.wake(&question)?, "{name}");
        assert_eq!(fixture.records()?.len(), 2, "{name}: a second wake");
        fixture.promote()?;
        fixture.run(&format!("{name}_woken"), None)?;
        assert!(!fixture.wake(&question)?, "{name}: woken twice");
        assert!(fixture.unread()?.is_empty());
    }
    let read = fixture.ask("frm_read")?;
    fixture.settle(&read, Some("Red"), true)?;
    fixture.promote()?;
    assert_eq!(fixture.standing(&read)?, QuestionWake::Settled);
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

#[test]
fn an_answer_joins_a_turn_and_never_opens_one() -> TestResult {
    let mut fixture = Fixture::new()?;
    let question = fixture.ask("frm_late")?;
    fixture.settle(&question, Some("Red"), true)?;
    let record = "msg_question_result_frm_late";
    // With no turn open, only its wake opens one: the wake carries the limits.
    assert_eq!(fixture.take(PromoteScope::SteerAtIdle)?, None);
    assert_eq!(fixture.records()?, [record]);
    assert!(fixture.wake(&question)?);
    assert_eq!(
        fixture.take(PromoteScope::SteerAtIdle)?.as_deref(),
        Some("msg_question_wake_frm_late")
    );
    assert_eq!(fixture.take(PromoteScope::SteerAtIdle)?, None);
    assert_eq!(fixture.take(PromoteScope::Steer)?.as_deref(), Some(record));
    Ok(())
}

#[test]
fn a_wake_taken_by_a_service_that_ended_is_made_again_until_a_turn_starts() -> TestResult {
    let mut fixture = Fixture::new()?;
    let question = fixture.ask("frm_crash")?;
    fixture.run("asked", None)?;
    fixture.run("asked", Some(Outcome::Succeeded))?;
    fixture.settle(&question, Some("Red"), true)?;
    let wakes = [
        "msg_question_wake_frm_crash",
        "msg_question_wake_2_frm_crash",
        "msg_question_wake_3_frm_crash",
    ];
    for wake in &wakes[..2] {
        assert!(fixture.wake(&question)?, "{wake}");
        let taken = fixture.take(PromoteScope::SteerAtIdle)?;
        assert_eq!(taken.as_deref(), Some(*wake));
        assert_eq!(
            fixture.unread()?.len(),
            1,
            "{wake}: the answer is still owed"
        );
    }
    // The turn of the third starts, so it is the last whatever ends it.
    assert_eq!(
        fixture.standing(&question)?,
        QuestionWake::Due(wakes[2].parse()?)
    );
    assert!(fixture.wake(&question)?);
    fixture.take(PromoteScope::SteerAtIdle)?;
    fixture.run("woken", None)?;
    assert_eq!(fixture.standing(&question)?, QuestionWake::Settled);

    // A service that ends there every time is not driven forever.
    let hopeless = fixture.ask("frm_hopeless")?;
    fixture.settle(&hopeless, Some("Red"), true)?;
    for _ in 0..MAX_LOST_WAKES {
        assert!(fixture.wake(&hopeless)?);
        fixture.take(PromoteScope::SteerAtIdle)?;
    }
    assert_eq!(fixture.standing(&hopeless)?, QuestionWake::Settled);
    Ok(())
}

#[test]
fn nobody_else_admits_an_input_under_a_questions_identity() -> TestResult {
    let mut fixture = Fixture::new()?;
    let question = fixture.ask("frm_taken")?;
    let forged = json!({"kind":"question_result", "questionID":"frm_taken"});
    for input in [
        "msg_question_result_frm_taken",
        "msg_question_wake_frm_taken",
        "msg_question_wake_2_frm_taken",
    ] {
        for refused in [fixture.send(input, Some(&forged))?, fixture.prompt(input)?] {
            assert!(
                matches!(refused, Err(InboxError::ReservedInput { .. })),
                "{input}"
            );
        }
    }
    // Its metadata alone makes no input a question's.
    fixture.send("msg_plugin", Some(&forged))??;
    assert_eq!(
        fixture.take(PromoteScope::SteerAtIdle)?.as_deref(),
        Some("msg_plugin")
    );
    fixture.settle(&question, Some("Red"), true)?;
    assert!(fixture.wake(&question)?);
    assert_eq!(fixture.records()?.len(), 2);
    Ok(())
}

#[test]
fn a_wake_event_that_is_not_the_questions_own_is_corruption() -> TestResult {
    let mut fixture = Fixture::new()?;
    let question = fixture.ask("frm_foreign")?;
    fixture.settle(&question, Some("Red"), true)?;
    let (session, input) = (fixture.session.clone(), "msg_other".parse()?);
    fixture.inbox.admit_synthetic(SyntheticAdmitRequest {
        event_id: &"evt_question_wake_frm_foreign".parse()?,
        session: &session,
        input: &input,
        text: "sent",
        description: None,
        metadata: None,
        delivery: DeliveryMode::Steer,
        resume: true,
        created_ms: 3,
    })?;
    assert!(matches!(
        fixture.standing(&question),
        Err(InboxError::Corruption { .. })
    ));
    Ok(())
}

#[test]
fn a_record_nobody_issued_does_not_hide_the_answers_still_owed() -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut owed = Vec::new();
    for index in 0..MAX_UNREAD_PAGE + 3 {
        let question = fixture.ask(&format!("frm_{index:03}"))?;
        fixture.settle(&question, Some("Red"), true)?;
        owed.push((fixture.session.clone(), question));
    }
    // A record under an answer's identity that its settlement did not issue,
    // as nobody can admit any more, whose metadata is no answer's either.
    let numeric = json!({"kind":"question_record", "questionID":7});
    let (event, session) = (fixture.event()?, fixture.session.clone());
    let question = fixture.ask("frm_beside")?;
    let store = fixture.inbox.store_mut();
    let settlement = Settlement {
        event: &"evt_beside".parse()?,
        form: &question,
        session: &session,
        answer: None,
        created_ms: 2,
    };
    FormService::settle_and_tell_on(store, settlement, |tx, held| {
        let request = SyntheticAdmitRequest {
            event_id: &event,
            session: &session,
            input: &"msg_question_result_frm_000a"
                .parse()
                .map_err(|_| InboxError::PendingBound("fixture"))?,
            text: "sent",
            description: None,
            metadata: Some(&numeric),
            delivery: DeliveryMode::Steer,
            resume: false,
            created_ms: 3,
        };
        Inbox::admit_owned_synthetic_within(tx, held, &request, false)?;
        Ok::<_, SettleError>(())
    })?;
    let first = fixture.inbox.unread_answers(None)?;
    assert_eq!(first.skipped.len(), 1, "{:?}", first.skipped);
    assert!(first.skipped[0].contains("frm_000a"));
    let second = fixture.inbox.unread_answers(first.next.as_deref())?;
    assert_eq!((second.skipped.len(), second.next), (0, None));
    let found: Vec<_> = first
        .questions
        .into_iter()
        .chain(second.questions)
        .collect();
    assert_eq!(found, owed);
    Ok(())
}

#[test]
fn an_answer_during_a_stop_does_not_undo_it() -> TestResult {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    // A stop nothing lifted needs nothing more.
    fixture.inbox.hold_native_mail_wakes(&session, 1)?;
    assert!(!fixture.inbox.hold_again_after_answer(&session, 1)?);
    let question = fixture.ask("frm_racing")?;
    fixture.settle(&question, Some("Red"), true)?;
    assert_eq!(fixture.inbox.native_mail_hold(&session)?, None);
    assert!(fixture.inbox.hold_again_after_answer(&session, 3)?);
    assert!(fixture.inbox.native_mail_hold(&session)?.is_some());
    assert!(matches!(
        fixture.wake(&question),
        Err(InboxError::NativeWakeHeld)
    ));
    Ok(())
}
