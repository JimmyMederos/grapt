//! Page progress in the ordinary governed fact log. No second queue or schema.
//! A page receipt commits together with healthy admissions; recovery settles
//! their original ACK debt before exposing its protocol-specific checkpoint.
use super::{
    read_budget::RecordByteBudget, refusal, require_bound_budgeted, RemoteMailboxInput,
    RemoteMailboxScope,
};
pub use crate::event::mail_progress::stream_id;
use crate::event::{mail_progress::*, AggregateId};
use crate::persistence::governed::GovernedTransaction;
pub use crate::persistence::mail_fact::DecodedMailProgress;
use crate::persistence::write_error::WriteError;
use crate::persistence::write_model::FencedWriter;
use grapt_types::remote_mail::{ack::DeliveryAdmissionAck, progress::*, *};
use grapt_types::{EventId, EventSeq, EventVersion};
use serde_json::Value;

#[derive(Debug)]
pub struct MailProgressPage {
    pub recorded: DecodedMailProgress,
    pub has_more: bool,
    pub decoded_bytes: usize,
    pub recovery: Vec<MailProgressRecovery>,
}
#[derive(Debug)]
pub struct MailProgressRecovery {
    pub ack: DeliveryAdmissionAck,
    pub delivery_pending: bool,
    pub repair_pending: bool,
    pub actionable: bool,
}
#[derive(Debug)]
pub struct RecordMailPage<'a> {
    pub scope: &'a RemoteMailboxScope,
    pub protocol: MailTransportVersion,
    pub previous: Option<&'a ExclusiveSourceCursor>,
    pub checkpoint: &'a ExclusiveSourceCursor,
    pub messages: &'a [RemoteMailboxInput],
    pub gaps: &'a [RefusedMailRow],
    pub decode_failures: &'a [MailDecodeFailure],
    pub created_ms: i64,
}
fn validate_references(
    conn: &rusqlite::Connection,
    scope: &RemoteMailboxScope,
    fact: &MailPageRecorded,
    max_bytes: usize,
) -> Result<(Vec<MailProgressRecovery>, usize), WriteError> {
    let mut recovery = Vec::with_capacity(fact.messages().len());
    let mut budget = RecordByteBudget::new(max_bytes);
    for reference in fact.messages() {
        let record = require_bound_budgeted(conn, scope, &reference.local_message, &mut budget)?;
        if record.ack().local_admission() != reference.admission
            || record.ack().canonical_message_digest() != &reference.digest
        {
            return Err(refusal(
                "mail progress admission reference differs from durable message",
            ));
        }
        recovery.push(MailProgressRecovery {
            ack: record.ack().clone(),
            delivery_pending: record.delivery_pending(),
            repair_pending: record.repair_pending(),
            actionable: record.actionable(),
        });
    }
    Ok((recovery, budget.used()))
}
pub(in crate::persistence) enum PreparedMailPage {
    Duplicate(Vec<DeliveryAdmissionAck>),
    Append {
        acks: Vec<DeliveryAdmissionAck>,
        event: EventId,
        aggregate: AggregateId,
        version: EventVersion,
        created_ms: i64,
        data: Value,
    },
}

fn stream(scope: &RemoteMailboxScope, protocol: MailTransportVersion) -> MailStream {
    MailStream {
        projects: scope.projects.clone(),
        principal: scope.principal.clone(),
        recipient: scope.recipient.clone(),
        protocol,
    }
}

pub(in crate::persistence) fn validate_mail_progress_context(
    conn: &rusqlite::Connection,
    scope: &RemoteMailboxScope,
    protocol: MailTransportVersion,
) -> Result<MailStreamId, WriteError> {
    let id = stream_id(scope, protocol).map_err(|e| refusal(e.to_string()))?;
    let other = stream_id(
        scope,
        if protocol == MailTransportVersion::V1 {
            MailTransportVersion::V2
        } else {
            MailTransportVersion::V1
        },
    )
    .map_err(|e| refusal(e.to_string()))?;
    let conflicting: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_family='mail' AND aggregate_id=?1)",
        [other.as_str()],
        |r| r.get(0),
    )?;
    if conflicting {
        return Err(refusal("mail transport checkpoint context mismatch"));
    }
    let recorded: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_family='mail' AND aggregate_id=?1)",
        [id.as_str()],
        |r| r.get(0),
    )?;
    if protocol == MailTransportVersion::V2 && !recorded {
        let legacy: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM mailbox_message WHERE recipient=?1)",
            [scope.recipient.as_str()],
            |r| r.get(0),
        )?;
        if legacy {
            return Err(refusal(
                "v2 requires its own recorded admission context; legacy debt is preserved",
            ));
        }
    }
    Ok(id)
}

pub(in crate::persistence) fn require_v1_mail_context(
    conn: &rusqlite::Connection,
    scope: &RemoteMailboxScope,
) -> Result<(), WriteError> {
    let id = stream_id(scope, MailTransportVersion::V2).map_err(|e| refusal(e.to_string()))?;
    let found: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_family='mail' AND aggregate_id=?1)",
        [id.as_str()],
        |r| r.get(0),
    )?;
    if found {
        return Err(refusal("mail transport checkpoint context mismatch"));
    }
    Ok(())
}

pub(in crate::persistence) fn prepare_mail_page_within(
    tx: &GovernedTransaction<'_>,
    input: RecordMailPage<'_>,
    writer: FencedWriter,
) -> Result<PreparedMailPage, WriteError> {
    let aggregate = AggregateId::Mail(
        stream_id(input.scope, input.protocol).map_err(|e| refusal(e.to_string()))?,
    );
    crate::persistence::election::fence(tx, &aggregate, writer.epoch())?;
    if input.protocol != MailTransportVersion::V2
        || input
            .messages
            .len()
            .saturating_add(input.gaps.len())
            .saturating_add(input.decode_failures.len())
            > 64
    {
        return Err(refusal("unsupported mail page recording context or count"));
    }
    if !input
        .messages
        .iter()
        .any(|m| &m.source_cursor == input.checkpoint)
        && !input.gaps.iter().any(|g| g.cursor() == input.checkpoint)
        && !input
            .decode_failures
            .iter()
            .any(|f| f.cursor() == input.checkpoint)
    {
        return Err(refusal(
            "mail checkpoint does not name an emitted page entry",
        ));
    }
    let id = stream_id(input.scope, input.protocol).map_err(|e| refusal(e.to_string()))?;
    let head = read_head(tx, input.scope, input.protocol)?;
    let duplicate = head
        .as_ref()
        .is_some_and(|h| &h.checkpoint == input.checkpoint);
    if !duplicate && head.as_ref().map(|h| &h.checkpoint) != input.previous {
        return Err(refusal("mail progress does not extend the durable prefix"));
    }
    let mut acks = Vec::with_capacity(input.messages.len());
    let mut references = Vec::with_capacity(input.messages.len());
    for message in input.messages {
        if !input.scope.same_recipient_binding(&message.scope) {
            return Err(refusal("foreign page receiving authority"));
        }
        let ack = super::admit_remote_mailbox_within(tx, &message.scope, message)?.ack;
        references.push(RecordedMail {
            local_message: ack.local_message().clone(),
            admission: ack.local_admission(),
            digest: ack.canonical_message_digest().clone(),
            enumerated_at: message.source_cursor.clone(),
        });
        acks.push(ack);
    }
    let fact = MailPageRecorded::new_with_decode_failures(
        stream(input.scope, input.protocol),
        input.previous.cloned(),
        input.checkpoint.clone(),
        references,
        input.gaps.to_vec(),
        input.decode_failures.to_vec(),
    )
    .map_err(WriteError::remote_mail_undecodable)?;
    let data = fact.encode();
    crate::persistence::mail_fact::bound_input(&data)?;
    if duplicate {
        if head.as_ref() != Some(&fact) {
            return Err(refusal(
                "duplicate mail page conflicts with durable progress",
            ));
        }
        return Ok(PreparedMailPage::Duplicate(acks));
    }
    let event: EventId = format!("evt_{}", crate::event::canonical_hash_hex(&data))
        .parse()
        .map_err(|_| refusal("mail progress event identity"))?;
    let version = EventVersion::new(1).ok_or_else(|| refusal("event version"))?;
    Ok(PreparedMailPage::Append {
        acks,
        event,
        aggregate: AggregateId::Mail(id),
        version,
        created_ms: input.created_ms,
        data,
    })
}

pub(in crate::persistence) fn remote_mail_progress_page(
    conn: &rusqlite::Connection,
    scope: &RemoteMailboxScope,
    protocol: MailTransportVersion,
    after: Option<EventSeq>,
    max_entries: u32,
    max_bytes: usize,
) -> Result<Option<MailProgressPage>, WriteError> {
    if max_bytes == 0 || max_entries == 0 {
        return Err(WriteError::RemoteMailProgressBudget);
    }
    let id = stream_id(scope, protocol).map_err(|e| refusal(e.to_string()))?;
    let mut statement=conn.prepare("SELECT CASE WHEN length(CAST(id AS BLOB))<=256 THEN id END,seq,created,CASE WHEN length(CAST(type AS BLOB))<=256 THEN type END,CASE WHEN length(CAST(data AS BLOB))<=262144 THEN data END,writer_epoch FROM event WHERE aggregate_family='mail' AND aggregate_id=?1 AND seq>?2 ORDER BY seq LIMIT 2")?;
    let lower = match after {
        None => -1,
        Some(seq) => i64::try_from(seq.value())
            .map_err(|_| refusal("mail progress recovery sequence exceeds SQL bound"))?,
    };
    let mut rows = statement.query(rusqlite::params![id.as_str(), lower])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let epoch: Option<i64> = row.get(5)?;
    if epoch.is_none_or(|epoch| epoch <= 0 || epoch > i64::from(u32::MAX)) {
        return Err(refusal("mail progress has no valid writer epoch"));
    }
    let raw: Option<String> = row.get(4)?;
    let raw = raw.ok_or_else(|| refusal("mail progress exceeds durable byte bound"))?;
    if raw.len() > max_bytes {
        return Err(WriteError::RemoteMailProgressBudget);
    }
    let fact = crate::persistence::mail_fact::decode_mail_fact(
        &row.get::<_, String>(0)?,
        id.as_str(),
        row.get(1)?,
        row.get(2)?,
        &row.get::<_, String>(3)?,
        &raw,
    )?;
    if fact
        .fact
        .messages()
        .len()
        .saturating_add(fact.fact.gaps().len())
        .saturating_add(fact.fact.decode_failures().len())
        > max_entries as usize
    {
        return Err(WriteError::RemoteMailProgressBudget);
    }
    let (recovery, reference_bytes) =
        validate_references(conn, scope, &fact.fact, max_bytes.saturating_sub(raw.len()))?;
    let has_more = rows.next()?.is_some();
    Ok(Some(MailProgressPage {
        recorded: fact,
        has_more,
        decoded_bytes: raw.len() + reference_bytes,
        recovery,
    }))
}

pub(in crate::persistence) fn remote_mail_progress_acks(
    conn: &rusqlite::Connection,
    scope: &RemoteMailboxScope,
    fact: &MailPageRecorded,
) -> Result<Vec<DeliveryAdmissionAck>, WriteError> {
    if fact.stream != stream(scope, fact.stream.protocol) {
        return Err(refusal(
            "mail progress belongs to another receiving authority",
        ));
    }
    validate_references(conn, scope, fact, 4_194_304)
        .map(|(rows, _)| rows.into_iter().map(|row| row.ack).collect())
}
type ProgressHead = (String, i64, i64, String, Option<String>, Option<i64>);
fn read_head(
    conn: &rusqlite::Connection,
    scope: &RemoteMailboxScope,
    protocol: MailTransportVersion,
) -> Result<Option<MailPageRecorded>, WriteError> {
    use rusqlite::OptionalExtension;
    let id = stream_id(scope, protocol).map_err(|e| refusal(e.to_string()))?;
    let row:Option<ProgressHead>=conn.query_row("SELECT CASE WHEN length(CAST(id AS BLOB))<=256 THEN id END,seq,created,CASE WHEN length(CAST(type AS BLOB))<=256 THEN type END,CASE WHEN length(CAST(data AS BLOB))<=262144 THEN data END,writer_epoch FROM event WHERE aggregate_family='mail' AND aggregate_id=?1 ORDER BY seq DESC LIMIT 1",[id.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
    row.map(|(event, seq, created, kind, raw, epoch)| {
        if epoch.is_none_or(|e| e <= 0 || e > i64::from(u32::MAX)) {
            return Err(refusal("mail progress has no valid writer epoch"));
        }
        let fact = crate::persistence::mail_fact::decode_mail_fact(
            &event,
            id.as_str(),
            seq,
            created,
            &kind,
            &raw.ok_or_else(|| refusal("oversized mail progress head"))?,
        )?
        .fact;
        validate_references(conn, scope, &fact, 4_194_304)?;
        Ok(fact)
    })
    .transpose()
}

#[cfg(test)]
mod aux_tests;
