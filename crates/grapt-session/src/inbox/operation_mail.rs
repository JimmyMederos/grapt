//! Sealed agent mail prepared by the inbox and captured with a send permit.
#[derive(Debug, thiserror::Error)]
pub enum OperationMailError {
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("{0}")]
    MalformedStoredJson(#[source] rusqlite::Error),
    #[error("{0}")]
    Write(#[from] grapt_store::WriteError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    InboxEvent(#[from] crate::inbox::InboxEventError),
    #[error("{0}")]
    Bound(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("{0}")]
    MissingSource(&'static str),
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("agent mail capture identity: {0}")]
    CaptureIdentity(#[source] grapt_types::IdError),
    #[error("{0}")]
    AgentMessage(#[source] grapt_store::agent_message::AgentMessageError),
    #[error("{0}")]
    Presentation(#[source] grapt_store::operation_mail::OperationMailDecodeError),
    #[error("{0}")]
    Render(#[source] grapt_store::operation_mail::QuoteMailError),
}

impl From<rusqlite::Error> for OperationMailError {
    fn from(source: rusqlite::Error) -> Self {
        if crate::stored_json::is_malformed(&source) {
            Self::MalformedStoredJson(source)
        } else {
            Self::Sqlite(source)
        }
    }
}

use crate::inbox::{InboxEvent, OperationDeliverySettlement};
use grapt_store::AggregateId;
use grapt_store::{
    AppendInput, AttemptRecordCeiling, EventStore, FencedWriter, GovernedTransaction,
};
use grapt_types::{
    DeliveryClaimId, EventId, EventSeq, EventVersion, MessageId, PhysicalAttemptId,
    RuntimeGeneration, SessionId, StepNumber, SubagentOperationId,
};
use serde_json::Value;

mod lineage;
mod message;
mod priority;

const MAX_BYTES: usize = 1024 * 1024;
const MAX_SOURCE_BYTES: usize = 1024 * 1024;
pub use grapt_store::operation_mail::PRESENTED_KIND;
use grapt_store::operation_mail::{MailExcerpt, OperationMailPresented, PRESENTED_TYPES_SQL};
/// The presented agent-mail rows one continuation window reads. The product's
/// structural probe mirrors it, so a window past it compacts before this read
/// would refuse (SC-COMPACT-01).
pub const MAX_PRESENTED_ROWS: usize = 1_280;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationMailReceipt {
    pub operation: SubagentOperationId,
    pub claim: DeliveryClaimId,
    pub generation: RuntimeGeneration,
}

#[derive(Clone)]
struct Item {
    input: MessageId,
    seq: u64,
    data: Value,
    receipt: Option<OperationMailReceipt>,
}

/// Its content and coordinates can only be obtained from committed inbox facts.
#[derive(Clone)]
pub struct OperationMailBatch {
    session: SessionId,
    step: StepNumber,
    items: Vec<Item>,
    content: Vec<String>,
    priority: Option<MessageId>,
    excerpt: Option<MailExcerpt>,
}

impl std::fmt::Debug for OperationMailBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperationMailBatch")
            .field("session", &self.session)
            .field("step", &self.step)
            .field("messages", &self.items.len())
            .finish_non_exhaustive()
    }
}

fn render(data: &Value) -> Result<String, OperationMailError> {
    grapt_store::operation_mail::quote_input(data).map_err(OperationMailError::Render)
}

fn capture_id(input: &MessageId) -> Result<EventId, OperationMailError> {
    format!("evt_agent_mail_{}", input.as_str())
        .parse()
        .map_err(OperationMailError::CaptureIdentity)
}

fn decode_item(session: &SessionId, seq: u64, data: Value) -> Result<Item, OperationMailError> {
    if data.pointer("/input/type").and_then(Value::as_str) == Some("agent-message") {
        let message = grapt_store::agent_message::AgentMessage::decode(&data)
            .map_err(OperationMailError::AgentMessage)?;
        if message.session != *session {
            return Err(OperationMailError::Conflict(
                "agent message belongs to another Session",
            ));
        }
        return Ok(Item {
            input: message.input,
            seq,
            data,
            receipt: None,
        });
    }
    let Some(InboxEvent::OperationDeliveryAdmitted {
        session: owner,
        input,
        subagent,
        claim,
        generation,
        settlement,
        artifact,
        ..
    }) = InboxEvent::decode("session.input.admitted", 1, &data)?
    else {
        return Err(OperationMailError::Invalid(
            "agent mail source is not an operation delivery",
        ));
    };
    if owner != *session
        || (settlement == OperationDeliverySettlement::Completed && artifact.is_none())
    {
        return Err(OperationMailError::Invalid(
            "agent mail source has foreign or incomplete coordinates",
        ));
    }
    Ok(Item {
        input,
        seq,
        data,
        receipt: Some(OperationMailReceipt {
            operation: subagent,
            claim,
            generation,
        }),
    })
}

fn pending_results(
    conn: &rusqlite::Connection,
    session: &SessionId,
    captured: bool,
) -> Result<Vec<Item>, OperationMailError> {
    let mut query = conn.prepare(
        "SELECT p.admitted_seq,
         CASE WHEN length(CAST(e.data AS BLOB))<=1048576 THEN e.data END,
         CASE WHEN length(CAST(p.id AS BLOB))<=512 THEN p.id END,
         CASE WHEN length(CAST(p.claim_id AS BLOB))<=512 THEN p.claim_id END,
         p.generation
         FROM session_operation_delivery_pending p LEFT JOIN event e
           ON e.aggregate_family='session' AND e.aggregate_id=p.session_id
           AND e.seq=p.admitted_seq AND e.type='session.input.admitted.1'
         WHERE p.session_id=?1 AND EXISTS(
           SELECT 1 FROM event c WHERE c.id='evt_agent_mail_' || p.id
         )=?2 ORDER BY p.admitted_seq LIMIT 8",
    )?;
    let mut rows = query.query((session.as_str(), captured))?;
    let mut items = Vec::new();
    let mut bytes = 0usize;
    while let Some(row) = rows.next()? {
        let seq = u64::try_from(row.get::<_, i64>(0)?)
            .map_err(|_| OperationMailError::Invalid("negative operation mail sequence"))?;
        let raw: Option<String> = row.get(1)?;
        let raw = raw.ok_or(OperationMailError::Bound(
            "agent mail source exceeds its read bound",
        ))?;
        let data = serde_json::from_str(&raw)?;
        let item = decode_item(session, seq, data)?;
        let input: Option<String> = row.get(2)?;
        let claim: Option<String> = row.get(3)?;
        let generation = row.get::<_, i64>(4)?;
        let receipt = item.receipt.as_ref().ok_or(OperationMailError::Invalid(
            "operation delivery projection points to arbitrary mail",
        ))?;
        if input.as_deref() != Some(item.input.as_str())
            || claim.as_deref() != Some(receipt.claim.as_str())
            || u64::try_from(generation).ok() != Some(receipt.generation.value())
        {
            return Err(OperationMailError::Conflict(
                "pending agent mail differs from its canonical admission",
            ));
        }
        let size = render(&item.data)?.len();
        if bytes.saturating_add(size) > MAX_BYTES {
            if items.is_empty() {
                return Err(OperationMailError::Bound(
                    "one agent result exceeds the presentation byte bound",
                ));
            }
            break;
        }
        bytes += size;
        items.push(item);
    }
    Ok(items)
}

fn pending(
    conn: &rusqlite::Connection,
    session: &SessionId,
    captured: bool,
) -> Result<Vec<Item>, OperationMailError> {
    let mut items = pending_results(conn, session, captured)?;
    if captured {
        return Ok(items);
    }
    items.extend(message::pending(conn, session)?);
    items.sort_by_key(|item| item.seq);
    let mut bytes = 0usize;
    let mut kept = Vec::new();
    for item in items.into_iter().take(8) {
        let size = render(&item.data)?.len();
        if bytes.saturating_add(size) > MAX_BYTES {
            if kept.is_empty() {
                return Err(OperationMailError::Bound(
                    "one agent message exceeds the presentation byte bound",
                ));
            }
            break;
        }
        bytes += size;
        kept.push(item);
    }
    Ok(kept)
}

impl OperationMailBatch {
    /// Pending operation deliveries retain their existing publication pacing;
    /// unrelated messages must not hold back a newly completed child result.
    pub fn has_unpresented_results(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<bool, OperationMailError> {
        Ok(!pending_results(store.connection(), session, false)?.is_empty())
    }

    pub fn has_unpresented(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<bool, OperationMailError> {
        Ok(!pending(store.connection(), session, false)?.is_empty())
    }

    pub fn prepare(
        store: &EventStore,
        session: &SessionId,
        step: StepNumber,
    ) -> Result<Option<Self>, OperationMailError> {
        Self::prepare_with_priority(store, session, step, None)
    }

    /// Include the bound cause of a newly claimed followup even when older
    /// queue-only mail fills the normal page. Capture retains the same permit.
    pub fn prepare_with_priority(
        store: &EventStore,
        session: &SessionId,
        step: StepNumber,
        priority: Option<&MessageId>,
    ) -> Result<Option<Self>, OperationMailError> {
        let items = priority::select(store.connection(), session, step, priority)?;
        if items.is_empty() {
            return Ok(None);
        }
        let content = items
            .iter()
            .map(|item| render(&item.data))
            .collect::<Result<_, _>>()?;
        Ok(Some(Self {
            session: session.clone(),
            step,
            items,
            content,
            priority: priority.cloned(),
            excerpt: None,
        }))
    }

    pub fn contents(&self) -> &[String] {
        &self.content
    }

    /// Convert a shrunk singleton batch to its zero-body retrieval
    /// reference, derived solely from the retained message's canonical
    /// source. Capture then records a zero-byte excerpt, so durable
    /// replay renders the identical reference and `read_history` can
    /// still fetch the full message.
    pub fn to_reference(mut self, read_history: bool) -> Result<Self, OperationMailError> {
        let [item] = self.items.as_slice() else {
            return Err(OperationMailError::Conflict(
                "retrieval reference requires one retained message",
            ));
        };
        let text =
            grapt_store::operation_mail::quote_reference(&item.data, &item.input, read_history)
                .map_err(OperationMailError::Render)?;
        self.excerpt = Some(MailExcerpt {
            bytes: 0,
            read_history,
        });
        self.content = vec![text];
        Ok(self)
    }

    /// A failed reservation rolls these facts back with the send permit.
    pub fn capture_within(
        &self,
        tx: &GovernedTransaction<'_>,
        attempt: &PhysicalAttemptId,
        step: StepNumber,
        writer: FencedWriter,
        ceiling: AttemptRecordCeiling,
        created_ms: i64,
    ) -> Result<(), OperationMailError> {
        if step != self.step {
            return Err(OperationMailError::Conflict(
                "agent mail batch belongs to another Step",
            ));
        }
        let mut current = priority::select(tx, &self.session, self.step, self.priority.as_ref())?;
        while current.len() > self.items.len() {
            let Some(index) = priority::last_optional(&current, self.priority.as_ref()) else {
                break;
            };
            current.remove(index);
        }
        if current.len() != self.items.len()
            || current
                .iter()
                .zip(&self.items)
                .any(|(current, item)| current.seq != item.seq || current.data != item.data)
        {
            return Err(OperationMailError::Conflict(
                "agent mail changed after request preparation",
            ));
        }
        for item in &self.items {
            let capture = OperationMailPresented {
                session: self.session.clone(),
                input: item.input.clone(),
                source_seq: EventSeq::new(item.seq),
                attempt: attempt.clone(),
                step,
                excerpt: self.excerpt,
            };
            let data = capture.encode();
            let id = capture_id(&item.input)?;
            EventStore::append_operation_mail_presentation_within(
                tx,
                AppendInput {
                    id: &id,
                    aggregate: AggregateId::Session(self.session.clone()),
                    writer,
                    kind_name: PRESENTED_KIND,
                    version: EventVersion::new(capture.version())
                        .ok_or(OperationMailError::Unsupported("mail event version"))?,
                    created_ms,
                    data: &data,
                },
                ceiling,
            )?;
        }
        Ok(())
    }

    /// Acknowledgement is safe only after the exact fact entered replayable context.
    pub fn captured_receipts(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<Vec<(OperationMailReceipt, i64)>, OperationMailError> {
        let mut result = Vec::new();
        for item in pending(store.connection(), session, true)? {
            let id = capture_id(&item.input)?;
            let (raw, created_ms, kind): (Option<String>, i64, String) =
                store.connection().query_row(
                    &format!(
                        "SELECT CASE WHEN length(CAST(data AS BLOB))<=12288 THEN data END, created,
                         type FROM event WHERE id=?1 AND aggregate_family='session'
                         AND aggregate_id=?2 AND type IN {PRESENTED_TYPES_SQL}"
                    ),
                    (id.as_str(), session.as_str()),
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
            let value: Value = serde_json::from_str(&raw.ok_or(OperationMailError::Bound(
                "captured agent mail exceeds its bound",
            ))?)?;
            let capture = OperationMailPresented::decode_type(&kind, &value)
                .map_err(OperationMailError::Presentation)?;
            if capture.source_seq.value() != item.seq
                || capture.input != item.input
                || capture.session != *session
            {
                return Err(OperationMailError::Conflict(
                    "captured agent mail differs from its canonical admission",
                ));
            }
            if created_ms < 0 {
                return Err(OperationMailError::Invalid(
                    "captured agent mail has negative time",
                ));
            }
            result.push((
                item.receipt.ok_or(OperationMailError::MissingSource(
                    "result acknowledgement has no operation receipt",
                ))?,
                created_ms,
            ));
        }
        Ok(result)
    }
}

/// Why captured mail could not be presented (SC-REL-07a). The two bounds are
/// capacity a compaction can answer; every other refusal is `Failed`.
#[derive(Debug, thiserror::Error)]
pub enum PresentedRowsError {
    /// More captures than one request presents.
    #[error("conversation exceeds bounded request context; compaction required")]
    Rows { limit: usize },
    /// The shared source-byte budget cannot cover the next source body.
    #[error("conversation exceeds bounded request context; compaction required")]
    SourceBytes { charge: usize, remaining: usize },
    #[error("{0}")]
    Failed(#[from] OperationMailError),
}

/// The same stable projection on restart, within the selected conversation cut.
/// A shared budget charges each source body before fetching it.
pub fn presented_rows_classified(
    store: &EventStore,
    session: &SessionId,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
    ceiling: u64,
    budget: Option<&mut usize>,
) -> Result<Vec<(u64, String)>, PresentedRowsError> {
    let mut default_budget = 4 * MAX_SOURCE_BYTES;
    let budget = budget.unwrap_or(&mut default_budget);
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), session)
            .map_err(OperationMailError::from)?
            .sql("seq");
    let mut query = store
        .connection()
        .prepare(&format!(
            "SELECT seq, CASE WHEN length(CAST(data AS BLOB))<=12288 THEN data END,
         CASE WHEN length(type)<=256 THEN type END FROM event
         WHERE aggregate_family='session' AND aggregate_id=?1
         AND type LIKE 'session.subagent-mail.presented.%' AND {visible}
         AND seq>=?2 AND seq<?3 AND seq<?4 ORDER BY seq LIMIT {}",
            MAX_PRESENTED_ROWS + 1
        ))
        .map_err(OperationMailError::from)?;
    let bound = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    let mut cursor = query
        .query((
            session.as_str(),
            from.map_or(0, |v| bound(v.value())),
            until.map_or(i64::MAX, |v| bound(v.value())),
            bound(ceiling),
        ))
        .map_err(OperationMailError::from)?;
    let mut result = Vec::new();
    while let Some(row) = cursor.next().map_err(OperationMailError::from)? {
        if result.len() == MAX_PRESENTED_ROWS {
            return Err(PresentedRowsError::Rows {
                limit: MAX_PRESENTED_ROWS,
            });
        }
        let seq = u64::try_from(row.get::<_, i64>(0).map_err(OperationMailError::from)?)
            .map_err(|_| OperationMailError::Invalid("negative captured mail sequence"))?;
        let kind: Option<String> = row.get(2).map_err(OperationMailError::from)?;
        let kind = kind.ok_or(OperationMailError::Unsupported(
            "unknown agent mail capture version",
        ))?;
        let raw: Option<String> = row.get(1).map_err(OperationMailError::from)?;
        let (capture, item) = captured_source(store, session, seq, &kind, raw, budget)?;
        let text = capture
            .quote(&item.data)
            .map_err(OperationMailError::Render)?;
        result.push((seq, text));
    }
    Ok(result)
}

fn captured_source(
    store: &EventStore,
    session: &SessionId,
    seq: u64,
    kind: &str,
    raw: Option<String>,
    budget: &mut usize,
) -> Result<(OperationMailPresented, Item), PresentedRowsError> {
    let value: Value = serde_json::from_str(&raw.ok_or(OperationMailError::Bound(
        "agent mail capture exceeds its read bound",
    ))?)
    .map_err(OperationMailError::from)?;
    let capture =
        OperationMailPresented::decode_type(kind, &value).map_err(|error| match error {
            grapt_store::operation_mail::OperationMailDecodeError::UnknownVersion => {
                OperationMailError::Unsupported("unknown agent mail capture version")
            }
            error => OperationMailError::Presentation(error),
        })?;
    let source = capture.source_seq.value();
    if capture.session != *session || source >= seq {
        return Err(OperationMailError::Invalid(
            "mail capture does not follow its own Session source",
        )
        .into());
    }
    let source_seq = i64::try_from(source)
        .map_err(|_| OperationMailError::Bound("mail source exceeds SQLite range"))?;
    let source_bytes: i64 = store
        .connection()
        .query_row(
            "SELECT length(CAST(data AS BLOB)) FROM event WHERE aggregate_family='session'
         AND aggregate_id=?1 AND seq=?2 AND type='session.input.admitted.1'",
            (session.as_str(), source_seq),
            |row| row.get(0),
        )
        .map_err(OperationMailError::from)?;
    let charge = usize::try_from(source_bytes)
        .ok()
        .filter(|size| *size <= MAX_SOURCE_BYTES)
        .and_then(|size| size.checked_add(128))
        .ok_or(OperationMailError::Bound(
            "captured mail source exceeds its bound",
        ))?;
    *budget = budget
        .checked_sub(charge)
        .ok_or(PresentedRowsError::SourceBytes {
            charge,
            remaining: *budget,
        })?;
    let raw: Option<String> = store.connection().query_row(
        "SELECT CASE WHEN length(CAST(data AS BLOB))<=1048576 THEN data END FROM event
         WHERE aggregate_family='session' AND aggregate_id=?1 AND seq=?2 AND type='session.input.admitted.1'",
        (session.as_str(), source_seq), |row| row.get(0),
    ).map_err(OperationMailError::from)?;
    let delivery: Value = serde_json::from_str(&raw.ok_or(OperationMailError::Bound(
        "captured mail source exceeds its bound",
    ))?)
    .map_err(OperationMailError::from)?;
    let item = decode_item(session, source, delivery)?;
    if item.input != capture.input {
        return Err(
            OperationMailError::Conflict("captured mail input differs from its source").into(),
        );
    }
    Ok((capture, item))
}

/// The whole message behind an excerpt this Session was offered, or one it
/// inherited from a Session it was forked from. A guessed id, an unpresented
/// message or a whole presentation resolves to nothing, so this cannot read
/// past the delivery queue or into a Session outside this one's lineage.
pub fn excerpt_source(
    store: &EventStore,
    session: &SessionId,
    input: &MessageId,
) -> Result<Option<String>, PresentedRowsError> {
    use rusqlite::OptionalExtension;
    let conn = store.connection();
    // A capture's id derives from its input, so one Session owns it.
    let row = conn
        .query_row(
            &format!(
                "SELECT CASE WHEN length(aggregate_id)<=512 THEN aggregate_id END, seq,
                 type, CASE WHEN length(CAST(data AS BLOB))<=12288 THEN data END
                 FROM event WHERE id=?1 AND aggregate_family='session' AND type IN {PRESENTED_TYPES_SQL}"
            ),
            [capture_id(input)?.as_str()],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(OperationMailError::from)?;
    let Some((owner, seq, kind, raw)) = row else {
        return Ok(None);
    };
    let owner: SessionId = owner
        .ok_or(OperationMailError::Bound(
            "mail capture owner exceeds its bound",
        ))?
        .parse()
        .map_err(|_| OperationMailError::Invalid("mail capture has no Session owner"))?;
    let seq = u64::try_from(seq)
        .map_err(|_| OperationMailError::Invalid("negative captured mail sequence"))?;
    if owner == *session
        && !grapt_store::history_visibility::HistoryVisibility::read(conn, session)
            .map_err(OperationMailError::from)?
            .contains(seq)
    {
        return Ok(None);
    }
    let mut budget = MAX_SOURCE_BYTES + 128;
    let (capture, item) = captured_source(store, &owner, seq, &kind, raw, &mut budget)?;
    if capture.input != *input || capture.excerpt.is_none() {
        return Ok(None);
    }
    if owner != *session && !lineage::inherited(conn, session, &owner, seq, capture.source_seq)? {
        return Ok(None);
    }
    Ok(Some(render(&item.data)?))
}

/// Whether a new result is itself progress beyond the previous compaction.
pub fn has_presented_since(
    store: &EventStore,
    session: &SessionId,
    head: EventSeq,
) -> Result<bool, OperationMailError> {
    let head = i64::try_from(head.value())
        .map_err(|_| OperationMailError::Bound("agent mail sequence exceeds SQLite range"))?;
    store
        .connection()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_family='session' AND aggregate_id=?1
         AND type LIKE 'session.subagent-mail.presented.%' AND seq>?2)",
            (session.as_str(), head),
            |row| row.get(0),
        )
        .map_err(OperationMailError::from)
}
