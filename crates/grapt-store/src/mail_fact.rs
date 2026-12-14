//! Remote-mail page progress facts use the ordinary fenced append, like
//! [`super::form_fact`]'s: the strict decoder for a stored row and the byte
//! bound an append checks before encoding.
use crate::decode::DecodeError;
use crate::event::mail_progress::{
    stream_id, MailPageRecorded, RemoteMailboxScope, MAX_MAIL_PROGRESS_BYTES,
};
use grapt_types::{EventId, EventSeq};
use serde_json::Value;

#[derive(Debug)]
pub struct DecodedMailProgress {
    pub seq: EventSeq,
    pub data: Value,
    pub fact: MailPageRecorded,
}

pub(in crate::persistence) fn bound_input(value: &Value) -> Result<(), DecodeError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_MAIL_PROGRESS_BYTES.saturating_sub(self.0) {
                return Err(std::io::Error::other("mail progress byte bound"));
            }
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter(0), value)
        .map_err(|_| DecodeError::MailProgress("payload byte bound"))
}

pub(in crate::persistence) fn decode_mail_fact(
    id: &str,
    aggregate: &str,
    seq: i64,
    _created: i64,
    kind: &str,
    data: &str,
) -> Result<DecodedMailProgress, DecodeError> {
    let bad = DecodeError::MailProgress;
    if kind != "mail.page.recorded.1" || data.len() > MAX_MAIL_PROGRESS_BYTES {
        return Err(bad("unsupported kind or byte bound"));
    }
    let _: EventId = id.parse().map_err(DecodeError::MailProgressIdentity)?;
    let text = data;
    let data: Value = serde_json::from_str(text).map_err(DecodeError::MailProgressJson)?;
    if crate::event::canonical_string(&data) != text {
        return Err(bad("noncanonical mail progress"));
    }
    if id != format!("evt_{}", crate::event::canonical_hash_hex(&data)) {
        return Err(bad(
            "mail progress event identity does not match canonical payload",
        ));
    }
    let fact = MailPageRecorded::decode(&data).map_err(DecodeError::MailProgressFact)?;
    let scope = RemoteMailboxScope {
        projects: fact.stream.projects.clone(),
        principal: fact.stream.principal.clone(),
        recipient: fact.stream.recipient.clone(),
    };
    if stream_id(&scope, fact.stream.protocol)
        .map_err(|_| bad("stream identity"))?
        .as_str()
        != aggregate
    {
        return Err(bad("payload receiving authority differs from aggregate"));
    }
    Ok(DecodedMailProgress {
        seq: EventSeq::new(u64::try_from(seq).map_err(|_| bad("negative sequence"))?),
        data,
        fact,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn malformed_progress_json_keeps_the_parser_cause_and_diagnostic() -> Result<(), Box<dyn Error>>
    {
        let error = decode_mail_fact("evt_progress", "mailbox", 1, 0, "mail.page.recorded.1", "{")
            .err()
            .ok_or("invalid JSON was admitted")?;
        assert!(matches!(error, DecodeError::MailProgressJson(_)));
        assert_eq!(error.to_string(), "mail progress is invalid: payload JSON");
        assert!(error
            .source()
            .is_some_and(|source| source.is::<serde_json::Error>()));
        Ok(())
    }
}
