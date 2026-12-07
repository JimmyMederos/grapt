//! Original patch receipts are canonical facts, independent of plugin output.
#[derive(Debug, thiserror::Error)]
pub enum PatchReceiptError {
    #[error("{0}")]
    Write(#[from] grapt_store::WriteError),
    #[error("{0}")]
    Session(#[from] crate::SessionStoreError),
    #[error("{0}")]
    Identity(#[from] grapt_types::IdError),
    #[error("patch receipt version refused")]
    VersionRefused,
}

use crate::SessionStore;
use grapt_store::event::session_patch::{self, PatchReceiptFact};
use grapt_store::{AggregateId, AppendInput, EventStore};
use grapt_types::{DeterministicAuthorities, EventId, EventVersion};

pub fn record(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    fact: &PatchReceiptFact,
) -> Result<(), PatchReceiptError> {
    SessionStore::over(store).record(fact.session())?;
    let aggregate = AggregateId::Session(fact.session().clone());
    store.elect_writer(&aggregate)?;
    let writer = store.fencing_token(&aggregate)?;
    let event: EventId = format!("evt_{}", authorities.mint().as_str()).parse()?;
    let data = session_patch::encode(fact);
    let (_, notices) = store.append(
        AppendInput {
            id: &event,
            aggregate,
            writer,
            kind_name: "session.patch.receipt",
            version: EventVersion::new(1).ok_or(PatchReceiptError::VersionRefused)?,
            created_ms: authorities.now().as_millis(),
            data: &data,
        },
        &mut [],
    )?;
    notices.discard();
    Ok(())
}
