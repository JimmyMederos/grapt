//! Local durable page receipt. Integrity gaps are observations, never mailbox
//! admissions; a checkpoint names a fully recorded page, not handled mail.
use grapt_types::remote_mail::{progress::*, *};
use grapt_types::{MailboxAdmissionSeq, MailboxMessageId, SeatRecipientId};
use serde_json::{json, Value};

#[derive(Debug, thiserror::Error)]
pub enum MailProgressError {
    #[error("mail page progress bounds or context")]
    BoundsOrContext,
    #[error("mail page repeats admissions or integrity coordinates")]
    RepeatedAdmissionsOrGaps,
    #[error("duplicate page position")]
    DuplicatePosition,
    #[error("checkpoint is not a final emitted page position")]
    MisplacedCheckpoint,
    #[error("mail transport context")]
    InvalidTransport,
    #[error("admission")]
    ZeroAdmission,
    #[error("empty local decode failure extension")]
    EmptyDecodeFailures,
    #[error("unknown local decode failure")]
    UnknownDecodeFailure,
    #[error("local decode failure cursor bound")]
    DecodeFailureCursorBound,
    #[error("gap range")]
    GapRange,
    #[error("gap start")]
    GapStart,
    #[error("gap end")]
    GapEnd,
    #[error("gap cause")]
    GapCause,
    #[error("gap bounds")]
    GapBounds,
    #[error("mail progress object")]
    NotObject,
    #[error("mail progress shape")]
    InvalidFields,
    #[error("mail progress text")]
    InvalidText,
    #[error("mail progress integer")]
    InvalidInteger,
    #[error("mail progress count")]
    ArrayBound,
    #[error("{0}")]
    RemoteIdentity(#[from] grapt_types::remote_mail::IdentityError),
    #[error("{0}")]
    MailboxIdentity(#[from] grapt_types::mailbox::MailboxIdentityError),
}

impl From<MailProgressError> for String {
    fn from(error: MailProgressError) -> Self {
        error.to_string()
    }
}

pub const MAX_MAIL_PROGRESS_BYTES: usize = 262_144;
/// Supplied separately from an incoming row by the authenticated binding owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMailboxScope {
    pub projects: ProjectPair,
    pub principal: SourcePrincipalId,
    pub recipient: SeatRecipientId,
}

/// The identity of one receiving relationship under one protocol: a digest
/// of its length-prefixed fields, so a page fact names the stream it was
/// recorded for.
pub fn stream_id(
    scope: &RemoteMailboxScope,
    protocol: MailTransportVersion,
) -> Result<MailStreamId, IdentityError> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for value in [
        "secode-mail-stream/1",
        scope.projects.source().as_str(),
        scope.projects.target().as_str(),
        scope.principal.as_str(),
        scope.recipient.as_str(),
        protocol.as_str(),
    ] {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value.as_bytes());
    }
    MailStreamId::try_new(format!("mail-{:x}", hash.finalize()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailStream {
    pub projects: ProjectPair,
    pub principal: SourcePrincipalId,
    pub recipient: SeatRecipientId,
    pub protocol: MailTransportVersion,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedMail {
    pub local_message: MailboxMessageId,
    pub admission: MailboxAdmissionSeq,
    pub digest: MailboxMessageDigest,
    pub enumerated_at: ExclusiveSourceCursor,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailPageRecorded {
    pub stream: MailStream,
    pub previous: Option<ExclusiveSourceCursor>,
    pub checkpoint: ExclusiveSourceCursor,
    messages: Vec<RecordedMail>,
    gaps: Vec<RefusedMailRow>,
    decode_failures: Vec<MailDecodeFailure>,
}
impl MailPageRecorded {
    pub fn new(
        stream: MailStream,
        previous: Option<ExclusiveSourceCursor>,
        checkpoint: ExclusiveSourceCursor,
        messages: Vec<RecordedMail>,
        gaps: Vec<RefusedMailRow>,
    ) -> Result<Self, MailProgressError> {
        Self::new_with_decode_failures(stream, previous, checkpoint, messages, gaps, Vec::new())
    }
    pub fn new_with_decode_failures(
        stream: MailStream,
        previous: Option<ExclusiveSourceCursor>,
        checkpoint: ExclusiveSourceCursor,
        messages: Vec<RecordedMail>,
        gaps: Vec<RefusedMailRow>,
        decode_failures: Vec<MailDecodeFailure>,
    ) -> Result<Self, MailProgressError> {
        let count = messages
            .len()
            .saturating_add(gaps.len())
            .saturating_add(decode_failures.len());
        if count == 0
            || count > 64
            || checkpoint.as_str().len() > 144
            || previous.as_ref() == Some(&checkpoint)
            || previous.as_ref().is_some_and(|c| c.as_str().len() > 144)
            || (stream.protocol == MailTransportVersion::V1
                && (!gaps.is_empty() || !decode_failures.is_empty()))
        {
            return Err(MailProgressError::BoundsOrContext);
        }
        let mut local = std::collections::BTreeSet::new();
        if messages.iter().any(|m| !local.insert(&m.local_message))
            || gaps.windows(2).any(|rows| rows[0].end() > rows[1].start())
        {
            return Err(MailProgressError::RepeatedAdmissionsOrGaps);
        }
        let mut cursors = std::collections::BTreeSet::new();
        for cursor in messages
            .iter()
            .map(|m| &m.enumerated_at)
            .chain(gaps.iter().map(|g| g.cursor()))
            .chain(decode_failures.iter().map(|f| f.cursor()))
        {
            if !cursors.insert(cursor) {
                return Err(MailProgressError::DuplicatePosition);
            }
        }
        if messages.last().map(|m| &m.enumerated_at) != Some(&checkpoint)
            && gaps.last().map(|g| g.cursor()) != Some(&checkpoint)
            && decode_failures.last().map(|f| f.cursor()) != Some(&checkpoint)
        {
            return Err(MailProgressError::MisplacedCheckpoint);
        }
        Ok(Self {
            stream,
            previous,
            checkpoint,
            messages,
            gaps,
            decode_failures,
        })
    }
    pub fn messages(&self) -> &[RecordedMail] {
        &self.messages
    }
    pub fn gaps(&self) -> &[RefusedMailRow] {
        &self.gaps
    }
    pub fn decode_failures(&self) -> &[MailDecodeFailure] {
        &self.decode_failures
    }
    pub fn encode(&self) -> Value {
        // Keep the exact existing payload/hash when there are no local failures.
        let mut value = json!({"receiving":{"source":self.stream.projects.source().as_str(),"target":self.stream.projects.target().as_str(),
            "principal":self.stream.principal.as_str(),"recipient":self.stream.recipient.as_str()},
            "transport":self.stream.protocol.as_str(),"previous":self.previous.as_ref().map(|c|c.as_str()),"checkpoint":self.checkpoint.as_str(),
            "admissions":self.messages.iter().map(|m|json!({"local_message":m.local_message.as_str(),"admission":m.admission.value(),"digest":m.digest.as_str(),"position":m.enumerated_at.as_str()})).collect::<Vec<_>>(),
            "integrity_gaps":self.gaps.iter().map(|g|json!({"indexed_label":g.indexed_id().map(|i|i.as_str()),"byte_range":[g.start(),g.end()],"cause":g.reason().as_str(),"position":g.cursor().as_str()})).collect::<Vec<_>>()});
        if !self.decode_failures.is_empty() {
            value["decode_failures"] =
                json!(self.decode_failures.iter().map(|failure|
                json!({"cause":"unknown-kind","position":failure.cursor().as_str()}))
                .collect::<Vec<_>>());
        }
        value
    }
    pub fn decode(value: &Value) -> Result<Self, MailProgressError> {
        exact(
            value,
            if value.get("decode_failures").is_some() {
                &[
                    "receiving",
                    "transport",
                    "previous",
                    "checkpoint",
                    "admissions",
                    "integrity_gaps",
                    "decode_failures",
                ]
            } else {
                &[
                    "receiving",
                    "transport",
                    "previous",
                    "checkpoint",
                    "admissions",
                    "integrity_gaps",
                ]
            },
        )?;
        let scope = &value["receiving"];
        exact(scope, &["source", "target", "principal", "recipient"])?;
        let stream = MailStream {
            projects: ProjectPair::new(
                SourceProjectId::try_new(text(scope, "source")?)?,
                TargetProjectId::try_new(text(scope, "target")?)?,
            ),
            principal: SourcePrincipalId::try_new(text(scope, "principal")?)?,
            recipient: SeatRecipientId::try_new(text(scope, "recipient")?)?,
            protocol: MailTransportVersion::parse(text(value, "transport")?)
                .ok_or(MailProgressError::InvalidTransport)?,
        };
        let previous = if value["previous"].is_null() {
            None
        } else {
            Some(ExclusiveSourceCursor::try_new(text(value, "previous")?)?)
        };
        let checkpoint = ExclusiveSourceCursor::try_new(text(value, "checkpoint")?)?;
        let mut messages = Vec::new();
        for v in array(value, "admissions")? {
            exact(v, &["local_message", "admission", "digest", "position"])?;
            messages.push(RecordedMail {
                local_message: MailboxMessageId::try_new(text(v, "local_message")?)?,
                admission: MailboxAdmissionSeq::new(number(v, "admission")?)
                    .ok_or(MailProgressError::ZeroAdmission)?,
                digest: MailboxMessageDigest::try_new(text(v, "digest")?)?,
                enumerated_at: ExclusiveSourceCursor::try_new(text(v, "position")?)?,
            });
        }
        let gaps = decode_integrity_gaps(value)?;
        let mut failures = Vec::new();
        if value.get("decode_failures").is_some() {
            let rows = array(value, "decode_failures")?;
            if rows.is_empty() {
                return Err(MailProgressError::EmptyDecodeFailures);
            }
            for row in rows {
                exact(row, &["cause", "position"])?;
                if text(row, "cause")? != "unknown-kind" {
                    return Err(MailProgressError::UnknownDecodeFailure);
                }
                failures.push(
                    MailDecodeFailure::unknown_kind(ExclusiveSourceCursor::try_new(text(
                        row, "position",
                    )?)?)
                    .ok_or(MailProgressError::DecodeFailureCursorBound)?,
                );
            }
        }
        Self::new_with_decode_failures(stream, previous, checkpoint, messages, gaps, failures)
    }
}
fn decode_integrity_gaps(value: &Value) -> Result<Vec<RefusedMailRow>, MailProgressError> {
    let mut gaps = Vec::new();
    for v in array(value, "integrity_gaps")? {
        exact(v, &["indexed_label", "byte_range", "cause", "position"])?;
        let id = if v["indexed_label"].is_null() {
            None
        } else {
            Some(RefusedIndexId::new(text(v, "indexed_label")?.to_owned())?)
        };
        let range = v["byte_range"]
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or(MailProgressError::GapRange)?;
        let start = range[0].as_u64().ok_or(MailProgressError::GapStart)?;
        let end = range[1].as_u64().ok_or(MailProgressError::GapEnd)?;
        let reason =
            RefusedRowReason::parse(text(v, "cause")?).ok_or(MailProgressError::GapCause)?;
        let cursor = ExclusiveSourceCursor::try_new(text(v, "position")?)?;
        gaps.push(
            RefusedMailRow::new(id, start, end, reason, cursor)
                .ok_or(MailProgressError::GapBounds)?,
        );
    }
    Ok(gaps)
}
fn exact(value: &Value, fields: &[&str]) -> Result<(), MailProgressError> {
    let object = value.as_object().ok_or(MailProgressError::NotObject)?;
    if object.len() != fields.len() || fields.iter().any(|key| !object.contains_key(*key)) {
        return Err(MailProgressError::InvalidFields);
    }
    Ok(())
}
fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, MailProgressError> {
    value[key].as_str().ok_or(MailProgressError::InvalidText)
}
fn number(value: &Value, key: &str) -> Result<u64, MailProgressError> {
    value[key]
        .as_u64()
        .filter(|n| *n > 0 && *n <= 9_007_199_254_740_991)
        .ok_or(MailProgressError::InvalidInteger)
}
fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], MailProgressError> {
    value[key]
        .as_array()
        .filter(|a| a.len() <= 64)
        .map(Vec::as_slice)
        .ok_or(MailProgressError::ArrayBound)
}
