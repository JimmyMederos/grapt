//! Ordered command results through the protocol loop and their UI consumers.
use crate::backend::tests::boundary_fixture::{Fixture, Result};
use crate::backend::{
    commands, first_prompt, followups, ledger::Ledger, Command, CommandId, Handoff, Outcome,
    Settled,
};
use crate::ui::{ActiveModal, Ui};
use grapt_client::{
    wire::session_id, Bounds, Client, ContractDouble, Fault, FormOperation, Operation, Transport,
    WireRequest,
};
use std::sync::mpsc;

#[derive(Default)]
struct Results {
    ledger: Ledger,
    submissions: first_prompt::Submissions,
    followups: followups::Submissions,
    model: Option<(CommandId, bool)>,
}
impl Results {
    fn collect(&mut self) {
        self.ledger
            .collect(&mut self.submissions, &mut self.followups, &mut self.model);
    }
}
fn client() -> Result<Client<ContractDouble>> {
    let mut client = Client::new(ContractDouble::new(), Bounds::PRODUCTION);
    client.refresh_projects()?;
    let project = client.projects().first().ok_or("project")?.clone();
    client.select_project(&project)?;
    let agent = client.agents().first().ok_or("agent")?.id.clone();
    client.select_agent(&agent)?;
    let model = client.models().first().ok_or("model")?.clone();
    client.select_model(&model)?;
    client.create_session()?;
    Ok(client)
}
fn done(text: &str, view: commands::View) -> commands::Completion {
    let mut done = commands::Completion::new(text);
    done.view = Some(view);
    done
}
fn settled(outcome: Outcome) -> Settled {
    Settled {
        id: CommandId::TEST,
        outcome,
    }
}

/// A human submission the service accepted.
fn accepted(text: &str) -> Outcome {
    let settlement = grapt_client::wire::session_id("ses_made")
        .map(crate::backend::SubmissionSettlement::Accepted)
        .unwrap_or(crate::backend::SubmissionSettlement::Refused(None));
    Outcome::Submission(text.into(), settlement, true)
}

#[test]
fn review_ledger_two_command_results_survive_a_pending_view_and_apply_in_order() -> Result {
    for commands in [["/status", "/models"], ["/models", "/status"]] {
        let fixture = Fixture::ready()?;
        let first = fixture.command(Command::Submit(commands[0].into()))?;
        let second = fixture.command(Command::Submit(commands[1].into()))?;
        let outcomes = fixture.outcomes(2)?;
        assert_eq!(
            outcomes.iter().map(|s| s.id).collect::<Vec<_>>(),
            [first, second]
        );
        assert!(
            outcomes
                .iter()
                .all(|s| matches!(s.outcome, Outcome::Command(_))),
            "{outcomes:?}"
        );
        let mut ui = Ui::new(false);
        ui.session_update(Some(fixture.session.clone()), false);
        assert!(crate::deliver(&mut ui, outcomes, true));
        assert_eq!(
            matches!(ui.modal, Some(ActiveModal::Models(_))),
            commands[1] == "/models"
        );
        assert_eq!(
            matches!(ui.modal, Some(ActiveModal::Usage(_))),
            commands[1] == "/status"
        );
        assert!(
            fixture.backend.updates.take().is_none(),
            "outcomes delivered only once"
        );
    }
    Ok(())
}

#[test]
fn review_ledger_two_submissions_and_two_model_results_keep_both_ids() -> Result {
    let fixture = Fixture::paused()?;
    let first = fixture.command(Command::Submit("first unsent".into()))?;
    let second = fixture.command(Command::Submit("second unsent".into()))?;
    let outcomes = fixture.outcomes(2)?;
    assert_eq!(
        outcomes.iter().map(|s| s.id).collect::<Vec<_>>(),
        [first, second]
    );
    let texts: Vec<_> = outcomes
        .iter()
        .filter_map(|s| match &s.outcome {
            Outcome::Submission(text, crate::backend::SubmissionSettlement::Refused(_), true) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["first unsent", "second unsent"]);
    let fixture = Fixture::ready()?;
    let first = fixture.command(Command::Model(fixture.model.clone()))?;
    let mut absent = fixture.model.clone();
    absent.id = grapt_client::wire::model_id("absent-model")?;
    let second = fixture.command(Command::Model(absent))?;
    let outcomes = fixture.outcomes(2)?;
    assert_eq!(
        outcomes.iter().map(|s| s.id).collect::<Vec<_>>(),
        [first, second]
    );
    assert!(matches!(outcomes[0].outcome, Outcome::Model(true)));
    assert!(matches!(outcomes[1].outcome, Outcome::Model(false)));
    let mut ui = Ui::new(false);
    ui.modal = Some(ActiveModal::Models(crate::models::Picker::default()));
    crate::deliver(&mut ui, outcomes, true);
    assert!(ui.modal.is_none());
    Ok(())
}

#[test]
fn review_ledger_two_form_replies_reach_their_board_drafts() -> Result {
    let fixture = Fixture::ready()?;
    let rows = {
        let mut source = fixture.source.lock().map_err(|_| "source lock")?;
        source
            .raise_form(&fixture.session, "First")
            .ok_or("first form")?;
        source
            .raise_form(&fixture.session, "Second")
            .ok_or("second form")?;
        let request = WireRequest::new(
            Operation::Form(FormOperation::SessionList),
            Some(&fixture.session),
            None,
        )?;
        grapt_client::wire::decode_session_forms(&source.call(&request)?.body)?
    };
    assert_eq!(rows.len(), 2);
    let mut ids = Vec::new();
    for row in &rows {
        ids.push(fixture.command(Command::Form(crate::forms::Request {
            target: crate::forms::Target::Session(fixture.session.clone()),
            form: row.clone(),
            decision: Some(crate::forms::Decision::Cancel),
        }))?);
    }
    let outcomes = fixture.outcomes(2)?;
    assert_eq!(outcomes.iter().map(|s| s.id).collect::<Vec<_>>(), ids);
    let mut ui = Ui::new(false);
    ui.forms.update(Some(fixture.session.clone()), None, rows);
    crate::deliver(&mut ui, outcomes, true);
    for index in 0..2 {
        assert_eq!(
            ui.forms.draft_state(index),
            Some(&grapt_client::wire::FormState::Cancelled)
        );
    }
    Ok(())
}

#[test]
fn review_ledger_an_unconfirmed_followup_keeps_its_origin_when_reconciliation_accepts_it() -> Result
{
    let mut client = client()?;
    let session = client.selected().ok_or("session")?.clone();
    client
        .peer_mut()
        .set_fault(Fault::PromptReplyLostUnconfirmed);
    let request = crate::followups::Request {
        session,
        text: "followup task".into(),
        files: vec![],
    };
    let (id, _) = Handoff::default().envelope(Command::Followup(request.clone()));
    let mut results = Results::default();
    assert!(results
        .followups
        .refuse(&client, &request, (true, id))
        .is_none());
    let (followup, first) = crate::backend::delivery::Followup::begin(&mut client, id, &request);
    let turn = crate::backend::step::Turn::Step(followup, first);
    let followup = crate::backend::step::run(&mut client, turn, |followup, _, done| {
        crate::backend::step::Turn::Settle(followup.settle(done))
    });
    assert!(results.followups.settled(&client, followup).0.is_err());
    assert!(client.has_unconfirmed_prompt());
    results.collect();
    let first = results.ledger.take();
    assert!(matches!(
        first[0].outcome,
        Outcome::Followup(crate::followups::Custody::Unconfirmed)
    ));
    assert_eq!(first[0].id, id);
    assert!(!client.retry_prompt("followup task")?);
    assert!(results.followups.reconcile(&client));
    results.collect();
    let final_result = results.ledger.take();
    assert!(matches!(
        final_result[0].outcome,
        Outcome::Followup(crate::followups::Custody::Accepted)
    ));
    assert_eq!(
        final_result[0].id, id,
        "reconciliation must retain the original command identity"
    );
    Ok(())
}

#[test]
fn a_followup_whose_confirmation_was_cut_short_stays_unconfirmed() -> Result {
    let mut client = client()?;
    let session = client.selected().ok_or("session")?.clone();
    client
        .peer_mut()
        .set_fault(Fault::PromptReplyLostUnconfirmed);
    let request = crate::followups::Request {
        session,
        text: "followup task".into(),
        files: vec![],
    };
    let (id, _) = Handoff::default().envelope(Command::Followup(request.clone()));
    let mut results = Results::default();
    let (followup, first) = crate::backend::delivery::Followup::begin(&mut client, id, &request);
    // The prompt's answer is lost; the reconnect then cuts its confirmation
    // read short, as a revoked attachment settles the lane's step.
    let Ok(grapt_client::Accepted::Next(call)) = first else {
        return Err("no prompt step".into());
    };
    let lost = grapt_client::TransportError::AfterSend {
        reason: "lost".into(),
    };
    assert!(matches!(
        client.accept(call, Err(lost)),
        Ok(grapt_client::Accepted::Next(_))
    ));
    let reconnected = grapt_client::TransportError::Unavailable {
        reason: "reconnected".into(),
    };
    let followup = followup.settle(Err(reconnected.into()));
    assert!(results.followups.settled(&client, followup).0.is_err());
    results.collect();
    assert!(matches!(
        results.ledger.take()[0].outcome,
        Outcome::Followup(crate::followups::Custody::Unconfirmed)
    ));
    Ok(())
}

#[test]
fn review_ledger_later_command_completion_retains_its_submit_identity() -> Result {
    let fixture = Fixture::ready()?;
    let id = fixture.command(Command::Submit("/mcps".into()))?;
    let outcomes = fixture.outcomes(2)?;
    assert!(outcomes.iter().any(|settled| matches!(
        settled.outcome,
        Outcome::Submission(_, crate::backend::SubmissionSettlement::Refused(_), false)
    )));
    let completion = outcomes
        .iter()
        .find(|settled| matches!(settled.outcome, Outcome::Command(_)))
        .ok_or("operator completion")?;
    assert_eq!(
        completion.id, id,
        "a later completion answers its initiating Submit"
    );
    Ok(())
}

#[test]
fn review_ledger_two_followup_custodies_and_later_submission_keep_order_and_origin() -> Result {
    let handoff = Handoff::default();
    let mut results = Results::default();
    let mut ids = Vec::new();
    for ticket in [1, 2] {
        let request = crate::followups::Request {
            session: session_id("ses_ledger")?,
            text: format!("task{ticket}"),
            files: vec![],
        };
        let (id, _) = handoff.envelope(Command::Followup(request));
        ids.push(id);
        results.followups.result = Some((id, crate::followups::Custody::Refused));
        results.collect();
    }
    let (submission, _) = handoff.envelope(Command::Submit("later".into()));
    results.collect();
    results.submissions.outcome = Some((
        submission,
        (
            "later".into(),
            crate::backend::SubmissionSettlement::Refused(None),
            true,
        ),
    ));
    results.collect();
    let outcomes = results.ledger.take();
    assert_eq!(
        outcomes.iter().map(|s| s.id).collect::<Vec<_>>(),
        [ids[0], ids[1], submission]
    );
    assert!(matches!(outcomes[0].outcome, Outcome::Followup(_)));
    assert!(matches!(outcomes[1].outcome, Outcome::Followup(_)));
    assert!(matches!(
        outcomes[2].outcome,
        Outcome::Submission(_, crate::backend::SubmissionSettlement::Refused(_), true)
    ));
    assert!(results.ledger.take().is_empty());
    Ok(())
}

#[test]
fn review_ledger_submissions_and_completions_apply_in_both_settlement_orders() {
    for submission_first in [true, false] {
        let mut ui = Ui::new(false);
        ui.input.composer.insert_str("draft");
        let mut completion = done("draft", commands::View::Status);
        completion.replacement = Some("expanded".into());
        let submission = settled(accepted("draft"));
        let completion = settled(Outcome::Command(Box::new(completion)));
        let outcomes = if submission_first {
            vec![submission, completion]
        } else {
            vec![completion, submission]
        };
        crate::deliver(&mut ui, outcomes, true);
        assert_eq!(
            ui.input.composer.lines(),
            &[if submission_first { "" } else { "expanded" }]
        );
        assert!(matches!(ui.modal, Some(ActiveModal::Usage(_))));
    }
}

#[test]
fn review_ledger_search_and_opening_completion_apply_in_both_orders() -> Result {
    let fixture = Fixture::ready()?;
    let agents = fixture.take()?.catalog.agents;
    assert!(!agents.is_empty());
    let mut found = agents[0].clone();
    found.row.id = session_id("ses_search_result")?;
    for search_first in [true, false] {
        let mut ui = Ui::new(false);
        ui.session.edit().agents = agents.clone();
        let search = settled(Outcome::Session(crate::sessions::Message::Search(
            crate::sessions::Search {
                query: String::new(),
                result: Ok(vec![found.clone()]),
                reach: grapt_client::CatalogReach::Read,
            },
        )));
        let open = settled(Outcome::Command(Box::new(done(
            "/sessions",
            commands::View::Sessions,
        ))));
        let outcomes = if search_first {
            vec![search, open]
        } else {
            vec![open, search]
        };
        crate::deliver(&mut ui, outcomes, true);
        let expected = if search_first {
            &agents[0].row.id
        } else {
            &found.row.id
        };
        let Some(ActiveModal::Sessions(picker)) = &ui.modal else {
            return Err("picker".into());
        };
        assert_eq!(
            picker.selected(&ui.session.agents, &ui.session.session_pins),
            Some(expected)
        );
    }
    Ok(())
}

#[test]
fn review_ledger_models_open_before_same_view_rows_fill_the_picker() -> Result {
    let fixture = Fixture::ready()?;
    let mut ui = Ui::new(false);
    crate::deliver(
        &mut ui,
        vec![settled(Outcome::Command(Box::new(done(
            "/models",
            commands::View::Models,
        ))))],
        true,
    );
    ui.model_update(
        Some(fixture.model.clone()),
        Some(vec![fixture.model.clone()]),
        None,
    );
    let Some(ActiveModal::Models(picker)) = &ui.modal else {
        return Err("model picker".into());
    };
    assert_eq!(picker.selected(), Some(&fixture.model));
    Ok(())
}

#[test]
fn review_ledger_send_second_producer_and_panic_quit_mint_one_identity_sequence() -> Result {
    let (commands, received) = mpsc::channel();
    let (wake, _ready) = mpsc::sync_channel(1);
    let backend = crate::backend::Backend {
        commands,
        updates: Handoff::default(),
        wake,
    };
    crate::backend::send(&backend, Command::Models)?;
    let other = backend
        .updates
        .envelope(Command::SessionSearch("other producer".into()));
    let other_id = other.0;
    backend.commands.send(other)?;
    drop(crate::PanicClose::new(&backend));
    let first = received.try_recv()?;
    let second = received.try_recv()?;
    assert!(first.0 < second.0);
    assert_eq!(second.0, other_id);
    assert!(matches!(first.1, Command::Models));
    assert!(matches!(second.1, Command::SessionSearch(_)));
    assert!(received.try_recv().is_err());
    // The panic close's quit is read apart from the intake.
    assert_eq!(backend.updates.take_quits().len(), 1);
    Ok(())
}

#[test]
fn review_ledger_not_current_only_defers_safety_and_still_settles_submissions() -> Result {
    let mut ui = Ui::new(false);
    ui.modal = Some(ActiveModal::Models(crate::models::Picker::default()));
    ui.input.composer.insert_str("new draft");
    let safety = done(
        "old",
        commands::View::NoticeText {
            notice: "prior effect".into(),
            rows: vec!["effect detail".into()],
        },
    );
    let outcomes = vec![
        settled(Outcome::Command(Box::new(done(
            "old",
            commands::View::Status,
        )))),
        settled(Outcome::Model(true)),
        settled(Outcome::Command(Box::new(safety))),
        settled(accepted("old draft")),
    ];
    crate::deliver(&mut ui, outcomes, false);
    assert!(matches!(ui.modal, Some(ActiveModal::Models(_))));
    assert_eq!(ui.input.composer.lines(), &["new draft"]);
    assert!(ui.publish_command_result(None));
    assert_eq!(ui.notices.command_notice.as_deref(), Some("prior effect"));
    // The deferred safety pane takes the one slot; nothing else is open.
    assert!(matches!(ui.modal, Some(ActiveModal::Command { .. })));
    assert_eq!(ui.input.composer.lines(), &["new draft"]);
    for current in [true, false] {
        let mut ui = Ui::new(false);
        ui.input.composer.insert_str("submitted draft");
        crate::deliver(&mut ui, vec![settled(accepted("submitted draft"))], current);
        assert_eq!(ui.input.composer.lines(), &[""]);
    }
    Ok(())
}

#[test]
fn a_sent_command_settling_after_navigation_still_consumes_its_draft() {
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("/review the change");
    ui.input.pending = Some("/review the change".into());
    let sent = || {
        let mut sent = commands::Completion::new("/review the change");
        sent.consume = true;
        sent.sent = true;
        vec![settled(Outcome::Command(Box::new(sent)))]
    };
    crate::deliver(&mut ui, sent(), false);
    assert_eq!(ui.input.composer.lines(), &[""]);
    assert!(ui.input.pending.is_none());
    // A newer retry's draft keeps both its text and its pending marker.
    ui.input.composer.insert_str("newer draft");
    ui.input.pending = Some("newer draft".into());
    crate::deliver(&mut ui, sent(), false);
    assert_eq!(ui.input.composer.lines(), &["newer draft"]);
    assert_eq!(ui.input.pending.as_deref(), Some("newer draft"));
}

#[test]
fn review_ledger_navigation_reshapes_every_pending_completion() -> Result {
    let mut results = Results::default();
    let old = session_id("ses_old")?;
    let new = session_id("ses_new")?;
    for view in [commands::View::Status, commands::View::Models] {
        let mut completion = done("old draft", view);
        completion.session = Some(old.clone());
        completion.consume = true;
        completion.replacement = Some("old expansion".into());
        results.submissions.command = Some((CommandId::TEST, completion));
        results.collect();
    }
    let mut reshaped = 0;
    for completion in results.ledger.completions() {
        assert!(!completion.keep_for(Some(&new)));
        reshaped += 1;
    }
    assert_eq!(reshaped, 2);
    let mut ui = Ui::new(false);
    ui.input.composer.insert_str("old draft");
    crate::deliver(&mut ui, results.ledger.take(), true);
    assert!(ui.modal.is_none());
    assert_eq!(ui.input.composer.lines(), &["old draft"]);
    Ok(())
}

#[test]
fn review_ledger_two_followup_refusals_survive_the_occupied_view() -> Result {
    let fixture = Fixture::paused()?;
    let mut ids = Vec::new();
    for ticket in [11, 12] {
        ids.push(
            fixture.command(Command::Followup(crate::followups::Request {
                session: fixture.session.clone(),
                text: format!("task {ticket}"),
                files: vec![],
            }))?,
        );
    }
    let outcomes = fixture.outcomes(2)?;
    assert_eq!(
        outcomes
            .iter()
            .map(|settled| settled.id)
            .collect::<Vec<_>>(),
        ids
    );
    for outcome in &outcomes {
        assert!(matches!(
            outcome.outcome,
            Outcome::Followup(crate::followups::Custody::Refused)
        ));
    }
    Ok(())
}

#[test]
fn review_ledger_submission_and_completion_survive_the_pending_view_in_both_orders() -> Result {
    for submission_first in [true, false] {
        let fixture = Fixture::ready()?;
        let texts = if submission_first {
            ["human task", "/status"]
        } else {
            ["/status", "human task"]
        };
        let mut ids = Vec::new();
        for text in texts {
            ids.push(fixture.command(Command::Submit(text.into()))?);
        }
        let outcomes = fixture.outcomes(2)?;
        assert_eq!(
            outcomes
                .iter()
                .map(|settled| settled.id)
                .collect::<Vec<_>>(),
            ids
        );
        let submission = usize::from(!submission_first);
        let completion = usize::from(submission_first);
        assert!(
            matches!(
                &outcomes[submission].outcome,
                Outcome::Submission(text, crate::backend::SubmissionSettlement::Accepted(_), true)
                    if text == "human task"
            ),
            "{outcomes:?}"
        );
        assert!(
            matches!(outcomes[completion].outcome, Outcome::Command(_)),
            "{outcomes:?}"
        );
        let mut ui = Ui::new(false);
        ui.session_update(Some(fixture.session.clone()), false);
        ui.input.composer.insert_str("human task");
        crate::deliver(&mut ui, outcomes, true);
        assert_eq!(ui.input.composer.lines(), &[""]);
        assert!(matches!(ui.modal, Some(ActiveModal::Usage(_))));
    }
    Ok(())
}

#[test]
fn review_ledger_a_stale_view_drops_form_replies_and_still_applies_session_messages() -> Result {
    let mut client = client()?;
    let session = client.selected().ok_or("session")?.clone();
    client
        .peer_mut()
        .raise_form(&session, "Question")
        .ok_or("form")?;
    let request = WireRequest::new(
        Operation::Form(FormOperation::SessionList),
        Some(&session),
        None,
    )?;
    let rows = grapt_client::wire::decode_session_forms(&client.peer_mut().call(&request)?.body)?;
    let form = rows.first().ok_or("form row")?.id.clone();
    let mut ui = Ui::new(false);
    ui.forms.update(Some(session.clone()), None, rows);
    let before = ui.forms.draft_state(0).cloned();
    let reply = crate::forms::Reply {
        target: crate::forms::Target::Session(session.clone()),
        form,
        state: Some(grapt_client::wire::FormState::Cancelled),
        validation_refused: false,
        note: "Form cancelled".into(),
    };
    let message = crate::sessions::Message::Managed {
        request: crate::sessions::Request::Rename {
            id: session,
            title: "New title".into(),
        },
        result: Err(grapt_client::ClientError::InvalidInput("rename refused").into()),
        refresh_error: None,
    };
    crate::deliver(
        &mut ui,
        vec![
            settled(Outcome::Form(reply)),
            settled(Outcome::Session(message)),
        ],
        false,
    );
    assert_eq!(ui.forms.draft_state(0), before.as_ref());
    assert!(ui.status.contains("rename refused"), "{}", ui.status);
    Ok(())
}

#[test]
fn review_ids_images_ignore_foreign_results_and_keep_retry_ownership() -> Result {
    let handoff = Handoff::default();
    let (owner, _) = handoff.envelope(Command::Submit("image prompt".into()));
    let (other, _) = handoff.envelope(Command::Submit("unrelated prompt".into()));
    let mut images = crate::images::Images::default();
    let image = |name: &str| -> Result<crate::images::Attachment> {
        let pixels = grapt_image::prepare_rgba(2, 2, vec![255; 16])?;
        Ok(crate::images::prepared(name.into(), pixels)?)
    };
    images.add(image("original.png")?)?;
    images.submission("image prompt".into())?;
    images.sent(owner);
    let revision = images.revision();
    assert!(!images.settle(other, crate::images::Settlement::Accepted));
    assert_eq!(images.revision(), revision);
    assert_eq!(images.len(), 1);
    assert!(!images.settle(owner, crate::images::Settlement::Unconfirmed));
    images.add(image("later.png")?)?;
    assert!(!images.settle(other, crate::images::Settlement::Rejected));
    assert!(images.settle(owner, crate::images::Settlement::Accepted));
    assert_eq!(images.len(), 1);
    assert!(!images.settle(owner, crate::images::Settlement::Accepted));
    let remaining = images.submission("later prompt".into())?;
    assert_eq!(
        serde_json::to_value(&remaining.files)?[0]["name"],
        "later.png"
    );
    assert!(images.settle_local(crate::images::Settlement::Accepted));
    assert_eq!(images.len(), 0);
    Ok(())
}
