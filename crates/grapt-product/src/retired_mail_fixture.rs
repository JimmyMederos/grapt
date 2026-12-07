//! Simulates what the retired mailbox consumer left in an event store.

use grapt_session::inbox::InboxProjector;
use grapt_store::{AggregateId, AppendInput, EventStore, RemoteMailWakeClaim};
use grapt_types::{EventVersion, SessionId};

pub(crate) fn record(
    store: &mut EventStore,
    claim: &RemoteMailWakeClaim,
    session: &SessionId,
    text: &str,
    created_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let id = "evt_retired_wake".parse()?;
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let data = serde_json::json!({
        "sessionID": session.as_str(),
        "inputID": "msg_retired_wake",
        "input": {
            "type": "synthetic",
            "rustAuthorized": true,
            "delivery": "queue",
            "nativeMailWake": true,
            "nativeMailTarget": null,
            "data": {"text": text, "description": "Native inbox wake", "metadata": claim.metadata()}
        }
    });
    let tx = store.governed_transaction()?;
    EventStore::append_within(
        &tx,
        AppendInput {
            id: &id,
            aggregate,
            writer,
            kind_name: "session.input.admitted",
            version: EventVersion::new(1).ok_or("version")?,
            created_ms,
            data: &data,
        },
        &mut [&mut InboxProjector],
    )?;
    claim.consume_within(&tx)?;
    tx.commit()?.discard();
    Ok(())
}
