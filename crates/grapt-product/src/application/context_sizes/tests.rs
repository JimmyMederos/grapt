//! What is refused rather than measured short, and what a rewind hides, over
//! a real ledger that a second connection damages as a disk could.
use super::*;
use grapt_session::inbox::{AdmitRequest, Inbox, PromoteScope};
use grapt_session::instruction::{InstructionProjector, InstructionService};
use grapt_session::{rewind, SessionSeed};
use grapt_store::artifact::{ArtifactKind, ArtifactStore as _, CaptureBound, Sensitivity};
use grapt_store::event::session_message::{
    encode_observed, encode_opened, AssistantMessageOpenedFact, UsageObservedFact,
};
use grapt_store::event::session_tool_terminal::{encode, ToolTerminalFact};
use grapt_store::{AggregateId, AppendInput, Appended, OsRandomIds, SystemClock};
use grapt_types::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const AGENT: &str = "reviewer";

struct Ledger {
    inbox: Inbox,
    raw: rusqlite::Connection,
    artifacts: FilesystemArtifactStore,
    session: SessionId,
    facts: u32,
    _root: tempfile::TempDir,
}

impl Ledger {
    fn open() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("ledger.sqlite3");
        let artifacts = FilesystemArtifactStore::open(
            root.path().join("artifacts"),
            b"context-sizes".to_vec(),
            Box::new(SystemClock),
        )?;
        let mut store = EventStore::open(&path, "context-sizes")?;
        InstructionService::ensure_tables(&mut store)?;
        let mut inbox = Inbox::new(store)?;
        let (clock, ids) = (SystemClock, OsRandomIds::seed()?);
        let authorities = DeterministicAuthorities::new(&clock, &ids);
        let directory = root.path().to_string_lossy().into_owned();
        let project = ProjectId::new("prj_sizes").ok_or("project")?;
        let seed = SessionSeed::new(project, directory, "sizes")?;
        let created = grapt_runtime::SessionPorts::new(&mut inbox, &authorities).create(&seed)?;
        Ok(Self {
            inbox,
            raw: rusqlite::Connection::open(&path)?,
            artifacts,
            session: created.session,
            facts: 0,
            _root: root,
        })
    }

    fn append(&mut self, kind: &str, version: u32, data: &Value) -> TestResult<u64> {
        self.facts += 1;
        let aggregate = AggregateId::Session(self.session.clone());
        let store = self.inbox.store_mut();
        store.elect_writer(&aggregate)?;
        let input = AppendInput {
            id: &format!("evt_sizes_{}", self.facts).parse()?,
            writer: store.fencing_token(&aggregate)?,
            aggregate,
            kind_name: kind,
            version: EventVersion::new(version).ok_or("version")?,
            created_ms: 1,
            data,
        };
        let (appended, notices) = store.append(input, &mut [])?;
        notices.discard();
        match appended {
            Appended::Committed { seq } => Ok(seq),
            _ => Err("a new fact reconciled".into()),
        }
    }

    fn prompt(&mut self, text: &str) -> TestResult<MessageId> {
        self.facts += 1;
        let input: MessageId = format!("msg_sizes_{}", self.facts).parse()?;
        let admitted: EventId = format!("evt_sizes_{}_in", self.facts).parse()?;
        let promoted: EventId = format!("evt_sizes_{}_on", self.facts).parse()?;
        self.inbox.admit(AdmitRequest {
            event_id: &admitted,
            session: &self.session,
            input: &input,
            text,
            delivery: DeliveryMode::Queue,
            resume: false,
            created_ms: 1,
        })?;
        self.inbox
            .promote_next(
                &self.session,
                PromoteScope::InputAtIdle,
                &mut || promoted.clone(),
                1,
            )?
            .ok_or("the prompt was not promoted")?;
        Ok(input)
    }

    fn rewind(&mut self, before: &MessageId) -> TestResult {
        let (clock, ids) = (SystemClock, OsRandomIds::seed()?);
        let authorities = DeterministicAuthorities::new(&clock, &ids);
        let cut = rewind::select(self.inbox.store(), &self.session, before)?;
        let store = self.inbox.store_mut();
        rewind::commit(store, &authorities, &cut, &mut [&mut InstructionProjector])?;
        Ok(())
    }

    /// Open the answer of `step`, count it when `usage` is given, and settle it.
    fn answer(&mut self, step: u32, usage: Option<AttemptUsage>, settled: bool) -> TestResult {
        let number = StepNumber::new(step).ok_or("step")?;
        let attempt = PhysicalAttemptId::new(format!("pat_{step}")).ok_or("attempt")?;
        let selection = AssistantSelection::new(
            AgentId::new(AGENT).ok_or("agent")?,
            ProviderId::new("openai").ok_or("provider")?,
            ModelId::new(format!("model-{step}")).ok_or("model")?,
            None,
        );
        let message = format!("msg_answer_{step}").parse()?;
        let opened = AssistantMessageOpenedFact::new(attempt.clone(), number, message);
        let opened = encode_opened(&opened.with_selection(selection));
        self.append("session.assistant-message.opened", 2, &opened)?;
        if let Some(usage) = usage {
            let observed = encode_observed(&UsageObservedFact::new(attempt, usage));
            self.append("session.usage.observed", 2, &observed)?;
        }
        if settled {
            let completion = ProviderCompletionDisposition::AssertedComplete;
            let ended =
                grapt_store::event::session_step_ended::StepEndedFact::new(number, completion);
            let ended = grapt_store::event::session_step_ended::encode(&ended);
            self.append("session.step.ended", 2, &ended)?;
        }
        Ok(())
    }

    /// One of Grapt's own calls, started.
    fn start(&mut self, call: &str, tool: &str) -> TestResult<u64> {
        let data = json!({"sessionID": self.session.as_str(), "assistantMessageID": "msg_answer_1",
            "callID": call, "name": tool, "execution": "local"});
        self.append("session.tool.input.started", 2, &data)
    }

    fn finish(&mut self, call: &str, output: &str) -> TestResult<u64> {
        let bound = CaptureBound::new(65_536, 65_536).ok_or("bound")?;
        let (kind, secret) = (ArtifactKind::CapturedOutput, Sensitivity::SecretBearing);
        let captured = self
            .artifacts
            .capture(std::io::Cursor::new(output), bound, kind, secret)?;
        let output =
            ToolTerminalArtifact::new(captured.reference().clone(), CaptureDisposition::Complete);
        let output = output.ok_or("artifact")?;
        let fact = ToolTerminalFact::new(
            PhysicalAttemptId::new("pat_1").ok_or("attempt")?,
            ToolCallId::new(call).ok_or("call")?,
            ToolTerminalOutcome::Completed {
                output: Some(output),
            },
        );
        self.append("session.tool.terminal", 1, &encode(&fact))
    }

    /// A call `parent` made of its own, started.
    fn nest(&mut self, parent: &str, call: &str) -> TestResult<u64> {
        let data = json!({"attempt": "pat_1", "parent": parent, "call": call, "tool": "read",
            "catalog": "schema-1", "input": {"id": "input-1", "length": 2,
                "digest": "sha256-input", "disposition": "complete"}});
        self.append("session.tool.nested.started", 1, &data)
    }

    fn damage(&self, seq: u64, data: &str) -> TestResult {
        let sql = format!("UPDATE event SET data = {data} WHERE aggregate_id = ?1 AND seq = ?2");
        let changed = self
            .raw
            .execute(&sql, (self.session.as_str(), i64::try_from(seq)?))?;
        assert_eq!(changed, 1, "nothing at {seq} to damage");
        Ok(())
    }

    fn read(&self) -> Result<(Sizes, Value), Refusal> {
        Sizes::read(self.inbox.store(), &self.artifacts, &self.session)
    }

    fn sizes(&self) -> TestResult<(Sizes, Value)> {
        Ok(self.read().map_err(|refused| told(&refused))?)
    }

    #[track_caller]
    fn refuses(&self, because: &str) {
        match self.read() {
            Ok((sizes, _)) => panic!("measured {sizes:?} despite: {because}"),
            Err(refused) => assert!(told(&refused).contains(because), "{}", told(&refused)),
        }
    }
}

fn told(refused: &Refusal) -> String {
    match refused {
        Refusal::InvalidRequest(said) => said.message().get().as_str().to_owned(),
        other => format!("{other:?}"),
    }
}

fn usage(field: impl Fn(u64) -> TestResult<UsageField>) -> TestResult<AttemptUsage> {
    Ok(AttemptUsage::observed(
        UsageField::ABSENT,
        field(11)?,
        field(7)?,
        UsageField::ABSENT,
        UsageField::ABSENT,
        UsageField::ABSENT,
        field(18)?,
        UsageObservationPhase::Terminal,
    ))
}

fn reported(count: u64) -> TestResult<UsageField> {
    Ok(UsageField::reported(TokenCount::new(count)?))
}

fn estimated(count: u64) -> TestResult<UsageField> {
    let policy = PolicyVersion::new("estimate.v1").ok_or("policy")?;
    Ok(UsageField::estimated(TokenCount::new(count)?, policy))
}

/// Only what its provider said of the newest settled answer counts: neither
/// an older answer's counts nor Grapt's own estimate stands in for it.
#[test]
fn tokens_are_the_newest_settled_answers_own_or_null() -> TestResult {
    let mut ledger = Ledger::open()?;
    ledger.answer(1, Some(usage(reported)?), true)?;
    let counted = json!({"input": 11, "output": 7, "cacheRead": null,
        "cacheWrite": null, "total": 18});
    assert_eq!(ledger.sizes()?.1, counted);
    // One still being given has settled nothing and counted nothing.
    ledger.answer(2, None, false)?;
    assert_eq!(ledger.sizes()?.1, counted);
    ledger.answer(3, None, true)?;
    assert_eq!(ledger.sizes()?.1, Value::Null, "an older answer's counts");
    // Counted while it is still being given.
    ledger.answer(4, Some(usage(reported)?), false)?;
    assert_eq!(ledger.sizes()?.1, counted);
    ledger.answer(5, Some(usage(estimated)?), true)?;
    assert_eq!(ledger.sizes()?.1, Value::Null, "an estimate");
    let partly = AttemptUsage {
        output_tokens: reported(7)?,
        ..usage(estimated)?
    };
    ledger.answer(6, Some(partly), true)?;
    let output = json!({"input": null, "output": 7, "cacheRead": null,
        "cacheWrite": null, "total": null});
    assert_eq!(ledger.sizes()?.1, output);
    Ok(())
}

/// The newest visible answer says what its agent ran on, and nothing does
/// before there is one.
#[test]
fn a_recorded_selection_is_the_newest_visible_answers() -> TestResult {
    let mut ledger = Ledger::open()?;
    let ran = |ledger: &Ledger| -> TestResult<Option<String>> {
        let ran = newest_selection(ledger.inbox.store(), &ledger.session)
            .map_err(|refused| told(&refused))?;
        Ok(ran.map(|ran| ran.model().as_str().to_owned()))
    };
    assert_eq!(ran(&ledger)?, None);
    ledger.prompt("first")?;
    ledger.answer(1, None, true)?;
    let second = ledger.prompt("second")?;
    ledger.answer(2, None, true)?;
    assert_eq!(ran(&ledger)?.as_deref(), Some("model-2"));
    ledger.rewind(&second)?;
    assert_eq!(ran(&ledger)?.as_deref(), Some("model-1"));
    Ok(())
}

#[test]
fn damaged_history_is_refused_and_never_measured_short() -> TestResult {
    let kinds = [
        ("session.assistant-message.opened", 2, "{}"),
        ("session.content.appended", 1, "{}"),
        ("session.step.ended", 2, "{}"),
        ("session.tool.terminal", 1, "{\"call\":\"call_1\"}"),
        // Whose call it was is not said, so its result could be the model's.
        ("session.tool.nested.started", 1, "{}"),
    ];
    for (kind, version, data) in kinds {
        let mut ledger = Ledger::open()?;
        ledger.prompt("kept")?;
        ledger.sizes()?;
        ledger.append(kind, version, &serde_json::from_str(data)?)?;
        ledger.refuses("history is damaged");
    }
    // A value that is not text is refused by the fold's own read of it.
    for (data, because) in [
        ("'not json'", "history is damaged"),
        ("X'FF00FE'", "history read failed"),
        ("printf('%.*c', 65537, 'x')", "history is damaged"),
    ] {
        for broken in ["start", "finish", "nested"] {
            let mut ledger = Ledger::open()?;
            let started = ledger.start("call_1", "read")?;
            let finished = ledger.finish("call_1", "out")?;
            // What a nested call returned is measured in its parent's output.
            let nested = ledger.nest("call_1", "call_child")?;
            ledger.finish("call_child", "inner output")?;
            assert_eq!(ledger.sizes()?.0.tool_results, 3);
            let seq = match broken {
                "start" => started,
                "finish" => finished,
                _ => nested,
            };
            ledger.damage(seq, data)?;
            ledger.refuses(because);
        }
    }
    Ok(())
}

/// Capture one delivered message as a turn's request would.
fn deliver(ledger: &mut Ledger, name: &str, step: u32) -> TestResult {
    use grapt_store::event::mail_presented::{MailPresented, PresentedMail};
    use grapt_store::{
        AttemptRecordCeiling, MailBindingExpectation, RemoteMailboxInput, RemoteMailboxScope,
        ReserveInput, TerminalCoordinates,
    };
    use grapt_types::remote_mail::*;
    let scope = RemoteMailboxScope {
        projects: ProjectPair::new(
            SourceProjectId::try_new("source")?,
            TargetProjectId::try_new("target")?,
        ),
        principal: SourcePrincipalId::try_new("coder")?,
        recipient: SeatRecipientId::try_new("coder")?,
    };
    let incoming = RemoteMailboxInput {
        scope: scope.clone(),
        protocol: ProtocolVersion::new("remote-seat-mail-transport/v1").ok_or("protocol")?,
        source_message: RemoteMailboxMessageId::try_new(name)?,
        source_binding: SourceBindingId::try_new("original")?,
        source_cursor: ExclusiveSourceCursor::try_new(format!("cursor-{name}"))?,
        sender: SourcePrincipalId::try_new("pilot")?,
        kind: SeatMessageKind::Handoff,
        body: MailboxBody::new("A delivered message.")?,
        source_created: SourceTimestamp::try_new("2026-10-13T00:00:00.000Z")?,
        refs: Vec::new(),
        supersedes: None,
        superseded_by: None,
        archive: SourceArchiveDisposition::Active,
        attention: MailAttention::Wake,
    };
    let session = ledger.session.clone();
    let store = ledger.inbox.store_mut();
    let key = InstructionKey::new("stateengine-identity").ok_or("key")?;
    InstructionService::put_entry(store, &session, &key, "bound-coder", 1)?;
    let binding = MailBindingExpectation::new(key, "bound-coder".into())?;
    let ack = store.admit_remote_mailbox(&scope, &incoming)?.ack;
    let posted = Some(SecondaryProjectionState::Posted);
    store.settle_remote_mailbox_delivery(&scope, &ack, posted)?;
    let attempt = PhysicalAttemptId::new(format!("pat_{name}")).ok_or("attempt")?;
    let step = StepNumber::new(step).ok_or("step")?;
    let most = std::num::NonZeroU32::new(4_096).ok_or("ceiling")?;
    let ceiling = AttemptRecordCeiling::new(most);
    let receipt = DurableAttemptReceipt::reserved(
        BoundedAttemptId::new(attempt.clone(), most).map_err(|e| format!("{e:?}"))?,
        BoundedSessionId::new(session.clone(), most).map_err(|e| format!("{e:?}"))?,
        step,
        AttemptOrdinal::new(1).ok_or("ordinal")?,
        ReservedMarker::new(Timestamp::from_millis(1)),
    );
    let mail = vec![PresentedMail {
        local_message: ack.local_message().clone(),
        source_message: ack.source_message().clone(),
        local_admission: ack.local_admission(),
        digest: ack.canonical_message_digest().clone(),
    }];
    let (projects, principal) = (scope.projects.clone(), scope.principal.clone());
    let recipient = scope.recipient.clone();
    let data = MailPresented::new(attempt.clone(), step, projects, principal, recipient, mail)?;
    let aggregate = AggregateId::Session(session);
    store.elect_writer(&aggregate)?;
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    let reserved = ReserveInput {
        receipt: &receipt,
        writer,
        terminal: &TerminalCoordinates::new(format!("evt_terminal_{name}").parse()?, 3),
        ceiling,
    };
    EventStore::reserve_attempt_receipt_within(&tx, &reserved)?;
    let sent = RequestSentMarker::new(Timestamp::from_millis(2));
    EventStore::permit_attempt_send_within(&tx, &attempt, writer, ceiling, sent)?;
    let input = AppendInput {
        id: &format!("evt_mail_{name}").parse()?,
        aggregate,
        writer,
        kind_name: "session.mail.presented",
        version: EventVersion::new(1).ok_or("version")?,
        created_ms: 2,
        data: &data.encode(),
    };
    EventStore::append_remote_mail_presentation_within(&tx, &scope, &binding, input, ceiling)?;
    tx.commit()?.discard();
    Ok(())
}

/// Mail delivered in a turn that was gone back on is no more in context than
/// the prompt it came with.
#[test]
fn mail_a_rewind_hid_is_not_measured() -> TestResult {
    let mut ledger = Ledger::open()?;
    ledger.prompt("first")?;
    deliver(&mut ledger, "kept", 1)?;
    let kept = ledger.sizes()?.0.conversation;
    assert!(kept > "first".len() as u64, "{kept}");
    let second = ledger.prompt("second")?;
    deliver(&mut ledger, "hidden", 2)?;
    let both = ledger.sizes()?.0.conversation;
    assert!(both > kept + "second".len() as u64, "{both}");
    ledger.rewind(&second)?;
    assert_eq!(ledger.sizes()?.0.conversation, kept);
    Ok(())
}

/// Visible mail is read as a request reads it, and refused when damaged or
/// past its bound. What a rewind hid takes no part in either.
#[test]
fn hidden_mail_is_neither_read_nor_counted_against_the_bound() -> TestResult {
    let window = (EventSeq::new(0), EventSeq::new(END));
    let bytes = |ledger: &Ledger, most| {
        mail_bytes(ledger.inbox.store(), &ledger.session, window, most)
            .map_err(|refused| told(&refused))
    };
    let mut ledger = Ledger::open()?;
    ledger.prompt("first")?;
    deliver(&mut ledger, "kept", 1)?;
    let kept = ledger.sizes()?.0.conversation;
    let store = ledger.inbox.store();
    let replayed = grapt_engine::continuation::mail::rows(store, &ledger.session, None, None, END)?;
    let shown: usize = replayed
        .iter()
        .map(|(_, item)| rows::context_item_text_bytes(item))
        .sum();
    assert_eq!(bytes(&ledger, 1)?, shown as u64);

    let second = ledger.prompt("second")?;
    for (step, name) in [(2, "hidden"), (3, "broken")] {
        deliver(&mut ledger, name, step)?;
    }
    assert!(bytes(&ledger, 2).is_err_and(|told| told.contains("more session.mail")));
    let broken: i64 = ledger.raw.query_row(
        "SELECT max(seq) FROM event WHERE type = 'session.mail.presented.1'",
        [],
        |row| row.get(0),
    )?;
    ledger.damage(broken.try_into()?, "'not json'")?;
    ledger.refuses("history is damaged: session.mail.presented.1");
    ledger.rewind(&second)?;
    assert_eq!(bytes(&ledger, 1)?, shown as u64);
    assert_eq!(ledger.sizes()?.0.conversation, kept);
    let moved = "UPDATE event SET seq = -1 WHERE id = 'evt_mail_kept'";
    assert_eq!(ledger.raw.execute(moved, [])?, 1);
    ledger.refuses("history is damaged: session.mail.presented.1 at -1");
    Ok(())
}

/// Calls a rewind hid read no image for what is left, however damaged they
/// are, and one call past the bound refuses the whole.
#[test]
fn image_readers_are_the_visible_calls_within_their_bound() -> TestResult {
    let mut ledger = Ledger::open()?;
    ledger.prompt("first")?;
    ledger.start("call_kept", "view_image")?;
    ledger.start("call_other", "bash")?;
    let second = ledger.prompt("second")?;
    let hidden = ledger.start("call_hidden", "read")?;
    let readers = |ledger: &Ledger, most| {
        let window = (EventSeq::new(0), EventSeq::new(END));
        image_readers(ledger.inbox.store(), &ledger.session, window, most)
            .map_err(|refused| told(&refused))
    };
    assert_eq!(readers(&ledger, 3)?.len(), 2);
    assert!(readers(&ledger, 2).is_err_and(|told| told.contains("more session.tool")));
    ledger.rewind(&second)?;
    ledger.damage(hidden, "printf('%.*c', 65537, 'x')")?;
    let left = readers(&ledger, 2)?;
    assert_eq!(left, HashSet::from(["call_kept".to_owned()]));
    ledger.sizes()?;
    Ok(())
}
