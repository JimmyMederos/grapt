//! A permission reply and a Session open through the running protocol loop.
use crate::backend::tests::boundary_fixture::{until, Fixture, Result};
use crate::backend::{Command, Outcome, Selection};
use grapt_client::{
    client::HistoryMove,
    wire::{PermissionReplyChoice, SessionWireId},
    Bounds, CatalogOperation, Client, ContractDouble, FormOperation, FramePoll, Operation,
    PermissionOperation, SessionOperation, Transport, WireRequest,
};
use std::time::Duration;
use tokio::time::Instant;

/// Answer an open ask and hold the reply's answer at the service.
fn held_reply(fixture: &Fixture) -> Result {
    fixture
        .source
        .lock()
        .map_err(|_| "source lock")?
        .ask_permission(&fixture.session, "Held reply question")
        .ok_or("permission")?;
    fixture.hint(Operation::Permission(PermissionOperation::RequestList));
    let ask = fixture
        .take_until(|update| update.permissions.active.is_some())?
        .permissions
        .active
        .ok_or("ask")?;
    fixture
        .gate
        .hold(Operation::Permission(PermissionOperation::SessionReply))?;
    fixture.command(Command::Reply(ask, PermissionReplyChoice::Once))?;
    until(|| fixture.gate.blocked())
}

#[test]
fn a_held_permission_reply_never_holds_the_protocol_loop() -> Result {
    let fixture = Fixture::ready()?;
    held_reply(&fixture)?;
    let held = Instant::now();
    // While the reply's answer is held, the loop still pumps and publishes.
    for frame in fixture.turn("streamed while the reply is held")? {
        fixture.frame(frame)?;
    }
    fixture.take_until(|update| update.activity.completion.is_some())?;
    // Well inside the HTTP allowance a blocked loop would wait out.
    assert!(
        held.elapsed() < Duration::from_secs(3),
        "{:?}",
        held.elapsed()
    );
    assert!(fixture.gate.blocked(), "the reply was still held");
    fixture.gate.release();
    fixture.take_until(|update| update.permissions.active.is_none())?;
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Permission(PermissionOperation::SessionReply))?,
        1
    );
    Ok(())
}

#[test]
fn the_final_wake_delivers_an_already_queued_interrupt() -> Result {
    let fixture = Fixture::ready()?;
    let backend = &fixture.backend;
    let stop = Command::InterruptSession(fixture.session.clone());
    backend.updates.handed();
    backend.commands.send(backend.updates.envelope(stop))?;
    backend.updates.stop();
    let _ = backend.wake.try_send(());
    let interrupt = Operation::Session(SessionOperation::Interrupt);
    until(|| fixture.gate.calls(interrupt).is_ok_and(|calls| calls == 1))
}

#[test]
fn quit_is_acknowledged_behind_a_held_reply_and_a_full_queue() -> Result {
    let fixture = Fixture::ready()?;
    held_reply(&fixture)?;
    for _ in 0..20 {
        fixture.command(Command::Models)?;
    }
    let held = Instant::now();
    fixture.barrier()?;
    assert!(
        held.elapsed() < Duration::from_secs(1),
        "{:?}",
        held.elapsed()
    );
    assert!(fixture.gate.blocked(), "the reply was still held");
    Ok(())
}

#[test]
fn a_submit_held_when_quit_arrives_never_reaches_the_service() -> Result {
    let fixture = Fixture::ready()?;
    held_reply(&fixture)?;
    let inputs = || -> Result<usize> {
        let source = fixture.source.lock().map_err(|_| "source lock")?;
        Ok(source.user_inputs(&fixture.session).len())
    };
    let before = inputs()?;
    fixture.command(Command::Submit("held behind the reply".into()))?;
    fixture.barrier()?;
    fixture.gate.release();
    fixture.take_until(|update| update.permissions.active.is_none())?;
    // Anything still held would run and reach the service within this window.
    let settled = Instant::now();
    while settled.elapsed() < Duration::from_secs(1) {
        assert_eq!(inputs()?, before, "a held submit reached the service");
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn commands_a_quit_discards_are_settled_and_later_sends_still_work() -> Result {
    let fixture = Fixture::ready()?;
    held_reply(&fixture)?;
    let submit = fixture.command(Command::Submit("discarded by the quit".into()))?;
    let select = fixture.command(Command::Select(Selection {
        id: fixture.session.clone(),
    }))?;
    fixture.barrier()?;
    let (mut refused, mut answered) = (false, false);
    fixture.take_until(|update| {
        refused |= update.outcomes.iter().any(|settled| {
            settled.id == submit
                && matches!(
                    &settled.outcome,
                    Outcome::Submission(_, crate::backend::SubmissionSettlement::Refused(_), true)
                )
        });
        answered |= update.selection == Some(select);
        refused && answered
    })?;
    // The terminal stayed open: the next prompt is sent as usual.
    fixture.gate.release();
    fixture.take_until(|update| update.permissions.active.is_none())?;
    let next = fixture.command(Command::Submit("sent after the close".into()))?;
    fixture.take_until(|update| {
        update.outcomes.iter().any(|settled| {
            settled.id == next
                && matches!(
                    &settled.outcome,
                    Outcome::Submission(_, crate::backend::SubmissionSettlement::Accepted(_), _)
                )
        })
    })?;
    Ok(())
}

#[test]
fn a_prompt_that_pages_to_the_tail_keeps_the_page_move_before_it() -> Result {
    let fixture = Fixture::ready()?;
    held_reply(&fixture)?;
    // Both wait behind the reply, then run in one pass and one publication.
    let browse = fixture.command(Command::Browse(HistoryMove::Latest))?;
    let prompt = fixture.command(Command::Submit("sent behind the page move".into()))?;
    fixture.gate.release();
    let update = fixture.take_until(|update| {
        update
            .transcript
            .navigation
            .iter()
            .any(|(id, ..)| *id == prompt)
    })?;
    let ids: Vec<_> = update
        .transcript
        .navigation
        .iter()
        .map(|(id, ..)| *id)
        .collect();
    assert_eq!(ids, [browse, prompt]);
    Ok(())
}

#[test]
fn a_prompt_refused_behind_a_pending_stop_settles_its_page_request() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Interrupt))?;
    fixture.command(Command::InterruptSession(fixture.session.clone()))?;
    until(|| fixture.gate.blocked())?;
    let prompt = fixture.command(Command::Submit("refused behind the stop".into()))?;
    fixture.take_until(|update| update.transcript.navigation_dropped.contains(&prompt))?;
    // Paging still answers afterwards.
    fixture.gate.release();
    let browse = fixture.command(Command::Browse(HistoryMove::Latest))?;
    fixture.take_until(|update| {
        update
            .transcript
            .navigation
            .iter()
            .any(|(id, ..)| *id == browse)
    })?;
    Ok(())
}

#[test]
fn a_retry_refused_behind_a_pending_stop_still_settles_its_draft() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Interrupt))?;
    fixture.command(Command::InterruptSession(fixture.session.clone()))?;
    until(|| fixture.gate.blocked())?;
    let retry = fixture.command(Command::Retry("refused behind the stop".into()))?;
    fixture.take_until(|update| {
        update.outcomes.iter().any(|settled| {
            settled.id == retry
                && matches!(
                    &settled.outcome,
                    Outcome::Submission(_, crate::backend::SubmissionSettlement::Refused(_), true)
                )
        })
    })?;
    fixture.gate.release();
    Ok(())
}

/// A command that reaches the service, built against a ready fixture, and
/// the operation its first request uses.
type LaneCommand = fn(&Fixture) -> Result<(Operation, Command)>;

fn lane_commands() -> [LaneCommand; 8] {
    [
        |_| {
            Ok((
                Operation::Session(SessionOperation::Prompt),
                Command::Submit("held prompt".into()),
            ))
        },
        |_| {
            Ok((
                Operation::Session(SessionOperation::MessageList),
                Command::Browse(HistoryMove::Beginning),
            ))
        },
        |fixture| {
            fixture.command(Command::Roster)?;
            let roster = fixture
                .take_until(|update| update.catalog.roster.is_some())?
                .catalog
                .roster;
            let agent = roster
                .and_then(|rows| rows.first().cloned())
                .ok_or("agent")?;
            Ok((
                Operation::Session(SessionOperation::AgentSelect),
                Command::ChooseAgent(agent.id),
            ))
        },
        |fixture| {
            fixture.command(Command::Models)?;
            let models = fixture
                .take_until(|update| update.catalog.models.is_some())?
                .catalog
                .models;
            let model = models.and_then(|rows| rows.into_iter().find(|row| row.enabled));
            Ok((
                Operation::Session(SessionOperation::ModelSelect),
                Command::Model(model.ok_or("model")?),
            ))
        },
        |_| {
            Ok((
                Operation::Session(SessionOperation::List),
                Command::SessionSearch("held".into()),
            ))
        },
        |fixture| {
            let request = crate::sessions::Request::Rename {
                id: fixture.session.clone(),
                title: "held rename".into(),
            };
            Ok((
                Operation::Session(SessionOperation::Rename),
                Command::ManageSession(request),
            ))
        },
        |fixture| {
            let mut source = fixture.source.lock().map_err(|_| "source lock")?;
            source.raise_form(&fixture.session, "Held").ok_or("form")?;
            let list = WireRequest::new(
                Operation::Form(FormOperation::SessionList),
                Some(&fixture.session),
                None,
            )?;
            let rows = grapt_client::wire::decode_session_forms(&source.call(&list)?.body)?;
            let request = crate::forms::Request {
                target: crate::forms::Target::Session(fixture.session.clone()),
                form: rows.into_iter().next().ok_or("form row")?,
                decision: Some(crate::forms::Decision::Cancel),
            };
            Ok((
                Operation::Form(FormOperation::SessionState),
                Command::Form(request),
            ))
        },
        |fixture| {
            let grant = serde_json::from_value(
                serde_json::json!({"scope": "session", "resource": "/workspace/held.txt"}),
            )?;
            let request = crate::grants::Request {
                session: fixture.session.clone(),
                grant,
            };
            Ok((
                Operation::Permission(PermissionOperation::SandboxGrantRevoke),
                Command::RevokeGrant(request),
            ))
        },
    ]
}

#[test]
fn every_lane_command_held_at_the_service_never_holds_the_protocol_loop() -> Result {
    for build in lane_commands() {
        let fixture = Fixture::ready()?;
        let (operation, command) = build(&fixture)?;
        fixture.gate.hold(operation)?;
        let id = fixture.command(command)?;
        until(|| fixture.gate.blocked())?;
        let held = Instant::now();
        for frame in fixture.turn("streamed while the command is held")? {
            fixture.frame(frame)?;
        }
        fixture.take_until(|update| update.activity.completion.is_some())?;
        assert!(held.elapsed() < Duration::from_secs(3), "{operation:?}");
        assert!(fixture.gate.blocked(), "{operation:?} was still held");
        fixture.gate.release();
        fixture.take_until(|update| {
            update.outcomes.iter().any(|settled| settled.id == id)
                || update
                    .transcript
                    .navigation
                    .iter()
                    .any(|(moved, ..)| *moved == id)
                || update.catalog.models.is_some()
        })?;
    }
    Ok(())
}

#[test]
fn a_quit_while_a_prompt_is_held_is_answered_once_the_prompt_settles() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Prompt))?;
    let prompt = fixture.command(Command::Submit("held when the quit arrives".into()))?;
    until(|| fixture.gate.blocked())?;
    let (reply, received) = std::sync::mpsc::sync_channel(1);
    crate::backend::request_quit(&fixture.backend, reply)?;
    assert!(
        received.recv_timeout(Duration::from_millis(300)).is_err(),
        "the quit was answered while the prompt was held"
    );
    fixture.gate.release();
    fixture.take_until(|update| {
        update.outcomes.iter().any(|settled| {
            settled.id == prompt
                && matches!(
                    &settled.outcome,
                    Outcome::Submission(_, crate::backend::SubmissionSettlement::Accepted(_), _)
                )
        })
    })?;
    received.recv_timeout(Duration::from_secs(5))??;
    // The prompt may have started an execution the view has not shown yet.
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::Interrupt))?,
        1
    );
    Ok(())
}

/// Hold the prompt's forms answer, then make live frames wait at the bridge
/// behind a catalog read queued after it.
fn hold_forms_and_frames(fixture: &Fixture, text: &str) -> Result<crate::backend::CommandId> {
    fixture
        .gate
        .hold(Operation::Form(FormOperation::SessionList))?;
    let prompt = fixture.command(Command::Submit(text.into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Form(FormOperation::SessionList))
    })?;
    fixture.hint(Operation::Session(SessionOperation::List));
    until(|| !fixture.catalog.load(std::sync::atomic::Ordering::Acquire))?;
    fixture.hint(Operation::Session(SessionOperation::List));
    Ok(prompt)
}

/// Raise a question in the service, after the held forms answer was built,
/// and return the live frame that announces it.
fn question_frame(fixture: &Fixture) -> Result<FramePoll> {
    let mut source = fixture.source.lock().map_err(|_| "source lock")?;
    source
        .raise_form(&fixture.session, "Asked meanwhile")
        .ok_or("form")?;
    let list = WireRequest::new(
        Operation::Form(FormOperation::SessionList),
        Some(&fixture.session),
        None,
    )?;
    let rows: serde_json::Value = serde_json::from_slice(&source.call(&list)?.body)?;
    let row = rows["data"]
        .as_array()
        .and_then(|rows| rows.first())
        .ok_or("form row")?;
    let session = &fixture.session;
    let created = serde_json::json!({"id":"evt_question_meanwhile","type":"form.created",
        "created":1,"durable":{"version":1,"seq":1,"aggregateID":session},
        "data":{"sessionID":session,"form":row}})
    .to_string();
    assert!(grapt_client::wire::session_form_changed(&created, session));
    Ok(FramePoll::Frame(created))
}

/// No prompt reaches the service while held, and it settles refused.
fn assert_kept_unsent(fixture: &Fixture, prompt: crate::backend::CommandId) -> Result {
    let released = Instant::now();
    while released.elapsed() < Duration::from_millis(500) {
        let sent = fixture
            .gate
            .calls(Operation::Session(SessionOperation::Prompt))?;
        assert_eq!(sent, 0, "the prompt was sent over the question");
        std::thread::sleep(Duration::from_millis(5));
    }
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == prompt))?;
    let settled = update.outcomes.iter().find(|settled| settled.id == prompt);
    assert!(
        settled.is_some_and(|settled| matches!(
            settled.outcome,
            Outcome::Submission(_, crate::backend::SubmissionSettlement::Refused(_), _)
        )),
        "the prompt was not refused"
    );
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::Prompt))?,
        0
    );
    Ok(())
}

#[test]
fn a_question_the_stream_carried_before_an_older_forms_answer_keeps_the_prompt_unsent() -> Result {
    let fixture = Fixture::ready()?;
    let prompt = hold_forms_and_frames(&fixture, "sent over a question")?;
    fixture.frame(question_frame(&fixture)?)?;
    fixture
        .gate
        .release_only(Operation::Form(FormOperation::SessionList));
    assert_kept_unsent(&fixture, prompt)
}

#[test]
fn a_gap_that_drops_a_question_keeps_an_older_forms_answer_from_sending() -> Result {
    let fixture = Fixture::ready()?;
    let prompt = hold_forms_and_frames(&fixture, "sent over a lost question")?;
    fixture.frame(question_frame(&fixture)?)?;
    // The catalog read stays held, so the question waits at the bridge while
    // the empty answer parks behind it; the gap then discards the question.
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::List))?;
    fixture
        .gate
        .release_only(Operation::Form(FormOperation::SessionList));
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::List))
    })?;
    fixture.frame(FramePoll::Gap)?;
    assert_kept_unsent(&fixture, prompt)
}

#[test]
fn a_gap_while_a_sent_prompt_is_confirmed_still_confirms_it() -> Result {
    let fixture = Fixture::ready()?;
    let inputs = || -> Result<usize> {
        let source = fixture.source.lock().map_err(|_| "source lock")?;
        Ok(source.user_inputs(&fixture.session).len())
    };
    let before = inputs()?;
    // The service accepts the prompt, but its answer is lost.
    fixture
        .gate
        .drop_next(Operation::Session(SessionOperation::Prompt))?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::MessageList))?;
    let prompt = fixture.command(Command::Submit("confirmed across a gap".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::MessageList))
    })?;
    fixture.frame(FramePoll::Gap)?;
    // The gap is taken before the held history read answers.
    fixture.take_until(|update| update.connection.stream_gap)?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == prompt))?;
    let settled = update.outcomes.iter().find(|settled| settled.id == prompt);
    assert!(
        settled.is_some_and(|settled| matches!(
            settled.outcome,
            Outcome::Submission(_, crate::backend::SubmissionSettlement::Accepted(_), _)
        )),
        "the sent prompt was not confirmed"
    );
    assert_eq!(inputs()?, before + 1);
    Ok(())
}

#[test]
fn a_followup_sent_on_the_lane_leaves_the_loop_live_until_it_is_accepted() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Prompt))?;
    let followup = fixture.command(Command::Followup(crate::followups::Request {
        session: fixture.session.clone(),
        text: "queued while the loop stays live".into(),
        files: vec![],
    }))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Prompt))
    })?;
    // The loop takes and publishes a frame while the service holds the send.
    fixture.frame(FramePoll::Gap)?;
    fixture.take_until(|update| update.connection.stream_gap)?;
    fixture.gate.release();
    let update = fixture
        .take_until(|update| update.outcomes.iter().any(|settled| settled.id == followup))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == followup
        && matches!(
            settled.outcome,
            Outcome::Followup(crate::followups::Custody::Accepted)
        )));
    Ok(())
}

#[test]
fn a_slash_read_held_at_the_service_leaves_the_loop_live_until_it_settles() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Catalog(CatalogOperation::WorkspaceDiff))?;
    let diff = fixture.command(Command::Submit("/diff".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Catalog(CatalogOperation::WorkspaceDiff))
    })?;
    // The loop takes and publishes a frame while the service holds the read.
    fixture.frame(FramePoll::Gap)?;
    fixture.take_until(|update| update.connection.stream_gap)?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == diff))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == diff
        && matches!(&settled.outcome, Outcome::Command(done) if done.consume)));
    Ok(())
}

#[test]
fn an_export_held_when_quit_is_acknowledged_reads_and_writes_nothing_more() -> Result {
    let fixture = Fixture::ready()?;
    {
        // More history than one export page holds, so the export has a
        // continuation still to read when the quit arrives.
        let mut source = fixture.source.lock().map_err(|_| "source lock")?;
        for turn in 0..110 {
            source.run_turn(
                &fixture.session,
                "earlier request",
                &format!("reply {turn}"),
            );
            while !matches!(source.poll_frame()?, FramePoll::Idle) {}
        }
    }
    let private = crate::test_support::Profile::new()?;
    let path = private.0.join("after-quit.json");
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::MessageList))?;
    let export = fixture.command(Command::Submit(format!(
        "/export json \"{}\"",
        path.display()
    )))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::MessageList))
    })?;
    let pages = fixture
        .gate
        .calls(Operation::Session(SessionOperation::MessageList))?;
    fixture.barrier()?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == export))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == export
        && matches!(&settled.outcome, Outcome::Command(done)
            if !done.consume && done.notice.contains("Closing"))));
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::MessageList))?,
        pages
    );
    assert!(!path.exists(), "the export was written after the quit");
    Ok(())
}

#[test]
fn a_session_change_held_at_the_service_leaves_the_loop_live_until_it_settles() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Rename))?;
    let rename = fixture.command(Command::Submit("/rename Renamed on the lane".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Rename))
    })?;
    // The loop takes and publishes a frame while the service holds the write.
    fixture.frame(FramePoll::Gap)?;
    fixture.take_until(|update| update.connection.stream_gap)?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == rename))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == rename
        && matches!(&settled.outcome, Outcome::Command(done)
            if done.consume && done.notice == "Session renamed.")));
    Ok(())
}

#[test]
fn a_session_change_answered_after_quit_sends_nothing_more() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Rename))?;
    let rename = fixture.command(Command::Submit("/rename Renamed before closing".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Rename))
    })?;
    let lists = fixture
        .gate
        .calls(Operation::Session(SessionOperation::List))?;
    fixture.barrier()?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == rename))?;
    // The write in flight was answered; the list re-read after it is not sent.
    assert!(update.outcomes.iter().any(|settled| settled.id == rename
        && matches!(&settled.outcome, Outcome::Command(done) if done.notice.contains("picker refresh failed"))));
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::List))?,
        lists
    );
    Ok(())
}

#[test]
fn a_resume_read_answered_after_quit_opens_no_session() -> Result {
    let fixture = Fixture::ready()?;
    let other = located_session(&fixture)?;
    // The open's final read is held when the quit is acknowledged.
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::SubagentModelGet))?;
    let resume = fixture.command(Command::Submit(format!(
        "/resume {}",
        grapt_client::wire::Spelled::spelled(&other)
    )))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::SubagentModelGet))
    })?;
    fixture.barrier()?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == resume))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == resume
        && matches!(&settled.outcome, Outcome::Command(done)
            if !done.consume && done.notice.contains("Closing"))));
    assert_eq!(update.selected.as_ref(), Some(&fixture.session));
    Ok(())
}

#[test]
fn a_retry_stopped_by_quit_reports_the_cut_unconfirmed() -> Result {
    let fixture = Fixture::ready()?;
    {
        let mut source = fixture.source.lock().map_err(|_| "source lock")?;
        source.run_turn(&fixture.session, "rewind this request", "a reply");
        while !matches!(source.poll_frame()?, FramePoll::Idle) {}
    }
    // The cut is held, then applied with its answer lost, so the client
    // owes one exact retry that the quit stops.
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Rewind))?;
    fixture
        .gate
        .drop_next(Operation::Session(SessionOperation::Rewind))?;
    let rewind = fixture.command(Command::Submit("/rewind".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Rewind))
    })?;
    fixture.barrier()?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == rewind))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == rewind
        && matches!(&settled.outcome, Outcome::Command(done)
            if done.notice == grapt_client::ClientError::RewindUnconfirmed.to_string())));
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::Rewind))?,
        1
    );
    Ok(())
}

#[test]
fn a_confirmed_new_session_stopped_by_quit_is_still_reported() -> Result {
    let fixture = Fixture::ready()?;
    // The creation is answered; its entry's final read is held at the quit.
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::SubagentModelGet))?;
    let new = fixture.command(Command::Submit("/new".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::SubagentModelGet))
    })?;
    fixture.barrier()?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == new))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == new
        && matches!(&settled.outcome, Outcome::Command(done)
            if done.consume && done.notice.contains("created but not opened"))));
    assert_eq!(update.selected.as_ref(), Some(&fixture.session));
    Ok(())
}

#[test]
fn a_resume_whose_required_read_is_stopped_by_quit_is_not_reported_opened() -> Result {
    let fixture = Fixture::ready()?;
    // Even for the Session already selected, a stopped required read is
    // the command's failure, never a resumed Session.
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Get))?;
    let resume = fixture.command(Command::Submit(format!(
        "/resume {}",
        grapt_client::wire::Spelled::spelled(&fixture.session)
    )))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Get))
    })?;
    fixture.barrier()?;
    fixture.gate.release();
    let update =
        fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == resume))?;
    assert!(update.outcomes.iter().any(|settled| settled.id == resume
        && matches!(&settled.outcome, Outcome::Command(done)
            if !done.consume && done.notice.contains("Closing"))));
    Ok(())
}

#[test]
fn frames_that_change_no_view_still_free_a_parked_prompt() -> Result {
    let fixture = Fixture::ready()?;
    let inputs = || -> Result<usize> {
        let source = fixture.source.lock().map_err(|_| "source lock")?;
        Ok(source.user_inputs(&fixture.session).len())
    };
    let before = inputs()?;
    // No view is taken from here on, so no paint is due to wake the loop.
    hold_forms_and_frames(&fixture, "freed by quiet frames")?;
    // Many more quiet frames than one pump takes; none changes a view.
    for n in 0..200 {
        let quiet = serde_json::json!({"id":format!("evt_quiet_{n}"),
            "type":"session.title.changed","created":1,"data":{"sessionID":fixture.session}});
        fixture.frame(FramePoll::Frame(quiet.to_string()))?;
    }
    fixture.gate.release();
    let released = Instant::now();
    while inputs()? == before {
        assert!(
            released.elapsed() < Duration::from_secs(1),
            "the parked prompt waited for an unrelated wake"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn a_page_move_in_flight_settles_after_a_quit_and_publications() -> Result {
    let fixture = Fixture::ready()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::MessageList))?;
    let browse = fixture.command(Command::Browse(HistoryMove::Beginning))?;
    until(|| fixture.gate.blocked())?;
    // Held behind the page move, then discarded by the quit.
    let submit = fixture.command(Command::Submit("discarded behind the page move".into()))?;
    fixture.barrier()?;
    let mut dropped = Vec::new();
    fixture.take_until(|update| {
        dropped.extend(update.transcript.navigation_dropped.iter().copied());
        dropped.contains(&submit)
    })?;
    fixture.gate.release();
    fixture.take_until(|update| {
        dropped.extend(update.transcript.navigation_dropped.iter().copied());
        update
            .transcript
            .navigation
            .iter()
            .any(|(moved, ..)| *moved == browse)
    })?;
    assert!(
        !dropped.contains(&browse),
        "the page move in flight was dropped"
    );
    Ok(())
}

#[test]
fn a_session_search_settles_while_startup_is_paused() -> Result {
    let fixture = Fixture::paused()?;
    let id = fixture.command(Command::SessionSearch("paused".into()))?;
    fixture.take_until(|update| update.outcomes.iter().any(|settled| settled.id == id))?;
    Ok(())
}

/// A question the service now asks in the fixture's Session, as listed.
fn raised_form(fixture: &Fixture) -> Result<grapt_client::wire::FormRow> {
    let mut source = fixture.source.lock().map_err(|_| "source lock")?;
    source
        .raise_form(&fixture.session, "Checked")
        .ok_or("form")?;
    let list = WireRequest::new(
        Operation::Form(FormOperation::SessionList),
        Some(&fixture.session),
        None,
    )?;
    let rows = grapt_client::wire::decode_session_forms(&source.call(&list)?.body)?;
    Ok(rows.into_iter().next().ok_or("form row")?)
}

/// A settled question used to leave "Answer confirmed" up as a red service
/// notice. One settled by someone else still says so.
#[test]
fn a_question_that_went_through_leaves_no_service_notice() -> Result {
    let fixture = Fixture::ready()?;
    let form = raised_form(&fixture)?;
    let cancel = || crate::forms::Request {
        target: crate::forms::Target::Session(fixture.session.clone()),
        form: form.clone(),
        decision: Some(crate::forms::Decision::Cancel),
    };
    let id = fixture.command(Command::Form(cancel()))?;
    let update = fixture.take_until(|update| update.outcomes.iter().any(|s| s.id == id))?;
    let mut ui = crate::ui::Ui::new(false);
    ui.status = update.status;
    assert_eq!(crate::ui::recovery::rows(&ui, 80), Vec::<String>::new());
    let answer = crate::forms::Request {
        decision: Some(crate::forms::Decision::Answer(Default::default())),
        ..cancel()
    };
    let id = fixture.command(Command::Form(answer))?;
    let update = fixture.take_until(|update| update.outcomes.iter().any(|s| s.id == id))?;
    ui.status = update.status;
    assert!(!crate::ui::recovery::rows(&ui, 80).is_empty());
    Ok(())
}

#[test]
fn a_quit_during_a_form_check_sends_no_decision() -> Result {
    let fixture = Fixture::ready()?;
    let form = raised_form(&fixture)?;
    fixture
        .gate
        .hold(Operation::Form(FormOperation::SessionState))?;
    let id = fixture.command(Command::Form(crate::forms::Request {
        target: crate::forms::Target::Session(fixture.session.clone()),
        form: form.clone(),
        decision: Some(crate::forms::Decision::Cancel),
    }))?;
    until(|| fixture.gate.blocked())?;
    fixture.barrier()?;
    fixture.gate.release();
    let update = fixture.take_until(|update| update.outcomes.iter().any(|s| s.id == id))?;
    let note = update
        .outcomes
        .iter()
        .find_map(|settled| match &settled.outcome {
            Outcome::Form(reply) if settled.id == id => Some(reply.note.clone()),
            _ => None,
        });
    assert_eq!(note.as_deref(), Some("Closing; no form response sent"));
    let source = fixture.source.lock().map_err(|_| "source lock")?;
    assert!(
        source
            .form_state(&form.id)
            .is_some_and(|state| state.is_open()),
        "the decision reached the service after the quit"
    );
    Ok(())
}

#[test]
fn a_pending_quit_runs_before_a_model_refresh_that_would_block() -> Result {
    let fixture = Fixture::paused()?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Get))?;
    fixture.backend.updates.request_refresh();
    let asked = Instant::now();
    fixture.barrier()?;
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "{:?}",
        asked.elapsed()
    );
    Ok(())
}

#[test]
fn a_held_session_open_keeps_the_old_session_live_until_it_installs() -> Result {
    let fixture = Fixture::ready()?;
    let other = located_session(&fixture)?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Get))?;
    let id = fixture.command(Command::Select(Selection { id: other.clone() }))?;
    until(|| fixture.gate.blocked())?;
    let held = Instant::now();
    // The turn's settlement reads the old Session again; keep it out.
    for frame in fixture.turn("streamed while the open is held")? {
        if !settles(&frame) {
            fixture.frame(frame)?;
        }
    }
    let live = fixture.take_until(|update| !update.transcript.rows.is_empty())?;
    assert!(
        held.elapsed() < Duration::from_secs(3),
        "{:?}",
        held.elapsed()
    );
    assert_eq!(live.selected.as_ref(), Some(&fixture.session));
    fixture.gate.release();
    fixture.take_until(|update| {
        update.selection == Some(id) && update.selected.as_ref() == Some(&other)
    })?;
    Ok(())
}

#[test]
fn a_refused_command_keeps_its_503_when_the_selection_moves_before_delivery() -> Result {
    use grapt_client::{CatalogOperation, Operation, SessionOperation};
    // A view waits in the hand-off for the whole sequence, so nothing is
    // published until the UI takes it below.
    let fixture = Fixture::ready()?;
    let other = located_session(&fixture)?;
    fixture
        .gate
        .refuse_next(Operation::Session(SessionOperation::SideQuestion))?;
    let side = fixture.command(Command::Submit("/side why".into()))?;
    // The client reads the refusal in the pass that settles the command, so
    // its result waits in the ledger before the selection is even queued.
    until(|| fixture.gate.refusals_read().is_ok_and(|read| read == 1))?;
    let select = fixture.command(Command::Select(Selection { id: other.clone() }))?;
    // A read of the new Session beyond its open steps comes only after the
    // backend switched to it.
    let spelled = grapt_client::wire::session_identity(&other)
        .as_str()
        .to_owned();
    until(|| {
        fixture
            .gate
            .requested(|operation, path| {
                path.contains(&spelled)
                    && !matches!(
                        operation,
                        Operation::Session(SessionOperation::Get)
                            | Operation::Catalog(CatalogOperation::ProjectCurrent)
                            | Operation::Session(SessionOperation::SubagentModelGet)
                    )
            })
            .is_ok_and(|seen| seen)
    })?;
    assert!(
        !fixture.backend.updates.vacant(),
        "the held view left early"
    );
    let mut ui = crate::ui::Ui::new(false);
    ui.views.pending = Some(select);
    let began = Instant::now();
    loop {
        let update = fixture.take()?;
        let shipped = update.outcomes.iter().any(|settled| settled.id == side);
        if shipped {
            assert_eq!(update.selected.as_ref(), Some(&other));
        }
        let current = ui.accept_selection_update(update.selection, &mut []);
        crate::deliver(&mut ui, update.outcomes, current);
        if shipped {
            break;
        }
        if began.elapsed() > Duration::from_secs(10) {
            return Err("the refusal never shipped".into());
        }
    }
    assert!(ui
        .notices
        .command_notice
        .as_deref()
        .is_some_and(|notice| notice.contains("503")));
    ui.session_update(Some(other), false);
    assert!(ui
        .notices
        .command_notice
        .as_deref()
        .is_some_and(|notice| notice.contains("503")));
    Ok(())
}

fn settles(frame: &FramePoll) -> bool {
    let (FramePoll::Frame(text) | FramePoll::Positioned { data: text, .. }) = frame else {
        return false;
    };
    ["succeeded", "failed", "interrupted", "session.idle"]
        .iter()
        .any(|kind| text.contains(kind))
}

/// A second Session in the fixture's project, created as the fixture's own.
fn located_session(fixture: &Fixture) -> Result<SessionWireId> {
    let mut source = fixture.source.lock().map_err(|_| "source lock")?;
    let mut client = Client::new(
        std::mem::replace(&mut *source, ContractDouble::new()),
        Bounds::PRODUCTION,
    );
    let created = (|| {
        client.refresh_projects()?;
        let project = client.projects().first().ok_or("project")?.clone();
        client.select_project(&project)?;
        let agent = client.agents().first().ok_or("agent")?.id.clone();
        client.select_agent(&agent)?;
        let model = client.models().first().ok_or("model")?.clone();
        client.select_model(&model)?;
        Ok::<_, Box<dyn std::error::Error>>(client.create_session()?)
    })();
    *source = std::mem::replace(client.peer_mut(), ContractDouble::new());
    created
}

/// A service that publishes new providers makes an open TUI re-read its
/// catalog and cache the new models, without a restart or a command.
#[test]
fn a_providers_advisory_rereads_the_catalog_and_caches_its_new_models() -> Result {
    let fixture = Fixture::ready()?;
    let cache = fixture.profile.0.join("tui-catalog.json");
    until(|| cache.exists())?;
    let published =
        || std::fs::read_to_string(&cache).is_ok_and(|text| text.contains("model-0004"));
    assert!(!published(), "the double starts with four models");
    {
        let mut source = fixture.source.lock().map_err(|_| "source lock")?;
        let current = std::mem::replace(&mut *source, ContractDouble::new());
        *source = current.with_model_catalog_of(5);
    }
    let advisory = serde_json::json!({
        "type":"providers.changed","id":"evt_providers_changed","created":1,"data":{}
    });
    fixture.frame(FramePoll::Frame(advisory.to_string()))?;
    until(published)?;
    Ok(())
}
