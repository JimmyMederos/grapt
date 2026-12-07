//! Global form facts use the ordinary fenced append and projection transaction.
//! The session-only legacy decoder remains unchanged.
use crate::decode::DecodeError;
use crate::event::EventKind;
use grapt_types::{EventId, EventSeq, FormId};
use serde_json::Value;

pub const MAX_FORM_FACT_BYTES: usize = 256 * 1024;

pub(in crate::persistence) fn bound_input(value: &Value) -> Result<(), DecodeError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_FORM_FACT_BYTES.saturating_sub(self.0) {
                return Err(std::io::Error::other("global form fact byte bound"));
            }
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter(0), value)
        .map_err(|_| DecodeError::Form("global form fact byte bound"))
}

#[derive(Debug, Clone)]
pub struct DecodedFormFact {
    pub id: EventId,
    pub form: FormId,
    pub seq: EventSeq,
    pub created_ms: i64,
    pub kind: EventKind,
    pub data: Value,
}

pub(in crate::persistence) fn decode_form_fact(
    id: &str,
    aggregate: &str,
    seq: i64,
    created_ms: i64,
    kind: &str,
    data: &str,
) -> Result<DecodedFormFact, DecodeError> {
    if data.len() > MAX_FORM_FACT_BYTES {
        return Err(DecodeError::Form("payload byte bound"));
    }
    let kind = EventKind::parse(kind).map_err(|_| DecodeError::Form("unknown kind"))?;
    if !kind.is_global_form() {
        return Err(DecodeError::Form("non-form kind"));
    }
    let form: FormId = aggregate
        .parse()
        .map_err(|_| DecodeError::Form("form identity"))?;
    let data: Value = serde_json::from_str(data).map_err(|_| DecodeError::Form("payload JSON"))?;
    if data.get("formID").and_then(Value::as_str) != Some(form.as_str()) {
        return Err(DecodeError::Form("payload owner disagrees with aggregate"));
    }
    Ok(DecodedFormFact {
        id: id
            .parse()
            .map_err(|_| DecodeError::Form("event identity"))?,
        form,
        seq: EventSeq::new(u64::try_from(seq).map_err(|_| DecodeError::Form("negative sequence"))?),
        created_ms,
        kind,
        data,
    })
}
