//! A Session's elected writer: the fencing token this store instance holds for
//! the Session aggregate, together with the gateway its writes go through.
//!
//! Election is an ownership act. A Location elects in `open_chain` after its
//! local setup refusals and before any provider stream opens, so those
//! refusals never take the Session from a rightful writer, and a chain it
//! opens cannot produce output nobody can store. Election is its own
//! transaction: a refusal after it, such as a failed lifecycle start, still
//! leaves the epoch moved; joining the two belongs with moving that lifecycle
//! write onto the gateway. The chain keeps this token for every Step terminal,
//! receipt and owner write: an election by another instance makes the store
//! refuse it, which is the point.

use grapt_event::AggregateId;
use grapt_inbox::InboxGateway;
use grapt_store::gateway::GatewayError;
use grapt_store::{FencedWriter, WriteError};
use grapt_types::SessionId;

#[derive(Debug, thiserror::Error)]
pub enum SessionWriterError {
    #[error("could not reach the store to elect a writer for session {session}: {source}")]
    Unreachable {
        session: String,
        #[source]
        source: GatewayError,
    },
    #[error("could not elect a writer for session {session}: {source}")]
    Refused {
        session: String,
        #[source]
        source: WriteError,
    },
}

/// The elected writer of one Session and the gateway its writes use.
#[derive(Debug, Clone)]
pub struct SessionWriter {
    gateway: InboxGateway,
    session: SessionId,
    writer: FencedWriter,
}

impl SessionWriter {
    /// Elect this store instance as the Session's writer, or keep the epoch it
    /// already holds.
    pub async fn elect(
        gateway: InboxGateway,
        session: SessionId,
    ) -> Result<Self, SessionWriterError> {
        let aggregate = AggregateId::Session(session.clone());
        // Exclusive: the held epoch is state of the writer's own store
        // instance, which no read snapshot carries.
        let elected = gateway
            .exclusive(move |inbox| {
                let store = inbox.store_mut();
                store.elect_writer(&aggregate)?;
                store.fencing_token(&aggregate)
            })
            .await
            .map_err(|source| SessionWriterError::Unreachable {
                session: session.as_str().to_owned(),
                source,
            })?;
        let writer = elected.map_err(|source| SessionWriterError::Refused {
            session: session.as_str().to_owned(),
            source,
        })?;
        Ok(Self {
            gateway,
            session,
            writer,
        })
    }

    /// The fencing token every write of this chain carries.
    pub fn writer(&self) -> FencedWriter {
        self.writer
    }

    /// The parts, for an owner that keeps them as its own fields.
    pub fn into_parts(self) -> (InboxGateway, SessionId, FencedWriter) {
        (self.gateway, self.session, self.writer)
    }
}
