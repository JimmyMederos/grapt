//! Verified loading and scope-checked lookup of persisted remote mailbox records.

use grapt_types::remote_mail::ack::DeliveryAdmissionAck;
use grapt_types::remote_mail::{
    RemoteMailboxMessageId, SecondaryProjectionState, SourcePrincipalId, SourceTimestamp,
};
use grapt_types::{MailboxMessageId, SeatMailboxMessage};

use crate::persistence::write_error::WriteError;

use super::codec::{decode_checked, Check};
use super::read_budget;
use super::{
    bounded_read_row, decode_row_checked, record_refusal, refusal, RemoteMailboxRecord,
    RemoteMailboxScope, StoredRow,
};

impl RemoteMailboxRecord {
    pub fn message(&self) -> &SeatMailboxMessage {
        &self.message
    }
    pub fn ack(&self) -> &DeliveryAdmissionAck {
        &self.metadata.ack
    }
    pub fn scope(&self) -> &RemoteMailboxScope {
        &self.metadata.scope
    }
    pub fn sender(&self) -> &SourcePrincipalId {
        &self.metadata.sender
    }
    pub fn source_created(&self) -> &SourceTimestamp {
        &self.metadata.source_created
    }
    /// The withdrawn message in the source's own identity, for a notification
    /// whose `id:` is also a source id. `superseded_by` is not exposed: it is
    /// derived locally, so a replayed capture would change as attention moved.
    pub fn supersedes_source(&self) -> Option<&RemoteMailboxMessageId> {
        self.metadata.supersedes.as_ref()
    }
    pub fn consumed(&self) -> bool {
        self.consumed
    }
    pub fn projection(&self) -> Option<SecondaryProjectionState> {
        self.metadata.projection
    }
}

pub(super) fn read_record(
    conn: &rusqlite::Connection,
    stored: &StoredRow,
) -> Result<RemoteMailboxRecord, WriteError> {
    read_record_budgeted(conn, stored, None, Check::Full)
}
pub(super) fn read_record_budgeted(
    conn: &rusqlite::Connection,
    stored: &StoredRow,
    budget: Option<&mut read_budget::RecordByteBudget>,
    check: Check,
) -> Result<RemoteMailboxRecord, WriteError> {
    let (_, seq) = decode_row_checked(stored, check)?;
    let (message, metadata) = decode_checked(&stored.record_bytes, check).map_err(|reason| {
        WriteError::MailboxUndecodable {
            message: stored.message_id.clone(),
            reason: Box::new(reason),
        }
    })?;
    // Cached: a scan reads this marker once per row it examines.
    let (acknowledged, consumed): (i64, i64) = conn
        .prepare_cached(
            "SELECT source_acknowledged, consumed FROM mailbox_message WHERE message_id = ?1",
        )?
        .query_row([&stored.message_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if !matches!(acknowledged, 0 | 1)
        || !matches!(consumed, 0 | 1)
        || (acknowledged == 1) != metadata.primary_witnessed
        || seq != metadata.ack.local_admission()
    {
        return Err(refusal(
            "remote admission, delivery or consumption marker disagrees with receipt",
        ));
    }
    // A later correction's backward edge is sufficient even when the older
    // DTO was not fetched again. Validate the successor before it can hide work.
    let successor = read_budget::successor(
        conn,
        metadata.scope.recipient.as_str(),
        message.id().as_str(),
        budget,
    )?;
    let superseded_locally = if let Some(successor) = successor {
        decode_row_checked(&successor, check)?;
        let (_, successor_metadata) =
            decode_checked(&successor.record_bytes, check).map_err(record_refusal)?;
        if successor_metadata.scope != metadata.scope {
            return Err(refusal("superseding row belongs to another remote scope"));
        }
        true
    } else {
        false
    };
    Ok(RemoteMailboxRecord {
        message,
        metadata,
        consumed: consumed == 1,
        superseded_locally,
    })
}
pub(super) fn require(
    conn: &rusqlite::Connection,
    scope: &RemoteMailboxScope,
    id: &MailboxMessageId,
) -> Result<RemoteMailboxRecord, WriteError> {
    let record = required_record(conn, id)?;
    if record.scope() != scope {
        return Err(refusal("remote mailbox scope does not match the separate expected principal/projects/recipient"));
    }
    Ok(record)
}
pub(super) fn require_bound(
    conn: &rusqlite::Connection,
    binding: &RemoteMailboxScope,
    id: &MailboxMessageId,
) -> Result<RemoteMailboxRecord, WriteError> {
    bound_record(binding, required_record(conn, id)?)
}

pub(super) fn bound_record(
    binding: &RemoteMailboxScope,
    record: RemoteMailboxRecord,
) -> Result<RemoteMailboxRecord, WriteError> {
    if !binding.same_recipient_binding(record.scope()) {
        return Err(refusal(
            "remote mailbox row does not match the authenticated target/principal/recipient",
        ));
    }
    Ok(record)
}
fn required_record(
    conn: &rusqlite::Connection,
    id: &MailboxMessageId,
) -> Result<RemoteMailboxRecord, WriteError> {
    let stored =
        bounded_read_row(conn, id.as_str())?.ok_or_else(|| WriteError::MailboxNotAdmitted {
            message: id.as_str().into(),
        })?;
    read_record(conn, &stored)
}
