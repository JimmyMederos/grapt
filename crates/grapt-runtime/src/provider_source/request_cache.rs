//! The diagnostic snapshot shares the send-permit transaction, never its lossy feed.
use grapt_store::event::request_cache::{self, RequestCacheFact, RequestCacheFactV2};
use grapt_store::{AggregateId, AppendInput, EventStore, FencedWriter, GovernedTransaction};
use grapt_types::request_cache::ContextCompilerMode;
use grapt_types::{EventId, EventVersion, IdAuthority};

#[derive(Debug, thiserror::Error)]
pub(super) enum RequestCacheError {
    #[error("request cache attempt exceeds 128 bytes")]
    AttemptBound,
    #[error("invalid request cache event identity")]
    EventId(#[source] grapt_types::IdError),
    #[error("request cache record exceeds byte bound")]
    RecordBound,
    #[error("event version")]
    Version,
    #[error("{0}")]
    Append(#[from] grapt_store::WriteError),
}

pub(super) fn record(
    tx: &GovernedTransaction<'_>,
    aggregate: &AggregateId,
    writer: FencedWriter,
    ids: &dyn IdAuthority,
    clock: &dyn crate::application::Clock,
    fact: RequestCacheFact,
    compiler_mode: Option<ContextCompilerMode>,
) -> Result<(), RequestCacheError> {
    if fact.attempt.as_str().len() > 128 {
        return Err(RequestCacheError::AttemptBound);
    }
    let id = format!("evt_{}", ids.mint().as_str())
        .parse::<EventId>()
        .map_err(RequestCacheError::EventId)?;
    let (version, data) = match compiler_mode {
        Some(mode) => (
            2u32,
            request_cache::encode_v2(&RequestCacheFactV2 {
                fact,
                boundary_reason: None,
                wire_bytes: None,
                stable_prefix_bytes: None,
                compiler_mode: Some(mode),
            }),
        ),
        None => (1u32, request_cache::encode(&fact)),
    };
    if data.to_string().len() > request_cache::MAX_RECORD_BYTES {
        return Err(RequestCacheError::RecordBound);
    }
    EventStore::append_within(
        tx,
        AppendInput {
            id: &id,
            aggregate: aggregate.clone(),
            writer,
            kind_name: request_cache::KIND,
            version: EventVersion::new(version).ok_or(RequestCacheError::Version)?,
            created_ms: clock.now_ms(),
            data: &data,
        },
        &mut [],
    )?;
    Ok(())
}
