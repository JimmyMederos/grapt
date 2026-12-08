//! A Session's elected writer: the fencing token this store instance holds for
//! the Session aggregate, together with the gateway its writes go through.
//!
//! Election is an ownership act. A Location elects in `open_chain` after its
//! local setup refusals and before any provider stream opens, so those
//! refusals never take the Session from a rightful writer, and a chain it
//! opens cannot produce output nobody can store. [`SessionWriter::elect_with`]
//! joins the election to the first write that needs it, such as a lifecycle
//! start, so a refusal of that write leaves the epoch where it was. The chain
//! keeps this token for every Step terminal,
//! receipt and owner write: an election by another instance makes the store
//! refuse it, which is the point.

use grapt_session::inbox::InboxGateway;
use grapt_store::event::AggregateId;
use grapt_store::gateway::GatewayError;
use grapt_store::{FencedWriter, GovernedTransaction, WriteError};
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
    /// The write joined to the election refused; neither committed.
    #[error("session {session}: {source}; its writer was not elected")]
    Joined {
        session: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl SessionWriterError {
    /// Whether this answer guarantees the election committed nothing. Every
    /// other answer may follow a COMMIT: read the store before acting on it.
    pub fn nothing_committed(&self) -> bool {
        match self {
            Self::Unreachable { source, .. } => source.nothing_committed(),
            Self::Refused {
                source:
                    WriteError::Election(_)
                    | WriteError::AggregateClaimed { .. }
                    | WriteError::ElectionWitness(_),
                ..
            }
            | Self::Joined { .. } => true,
            Self::Refused { .. } => false,
        }
    }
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

    /// Elect as [`Self::elect`] does, and run `work` with the new token in
    /// the same transaction: both commit, or neither does and the store's
    /// writer and this instance's held epoch stay as they were.
    pub async fn elect_with<T, F, E>(
        gateway: InboxGateway,
        session: SessionId,
        work: F,
    ) -> Result<(Self, T), SessionWriterError>
    where
        F: FnOnce(&GovernedTransaction<'_>, FencedWriter) -> Result<T, E> + Send + 'static,
        E: std::error::Error + Send + Sync + 'static,
        T: Send + 'static,
    {
        let aggregate = AggregateId::Session(session.clone());
        let elected = gateway
            .exclusive(move |inbox| {
                inbox
                    .store_mut()
                    .elect_writer_with(&aggregate, |tx, writer| {
                        work(tx, writer).map(|done| (writer, done))
                    })
            })
            .await
            .map_err(|source| SessionWriterError::Unreachable {
                session: session.as_str().to_owned(),
                source,
            })?;
        let (_, (writer, done)) = elected
            .map_err(|source| SessionWriterError::Refused {
                session: session.as_str().to_owned(),
                source,
            })?
            .map_err(|source| SessionWriterError::Joined {
                session: session.as_str().to_owned(),
                source: Box::new(source),
            })?;
        Ok((
            Self {
                gateway,
                session,
                writer,
            },
            done,
        ))
    }

    /// After an election whose outcome is unconfirmed: in ONE immediate
    /// transaction, `check` reads the Session's current state, and only when
    /// it accepts does this hold the writer this store instance durably is. Elects
    /// nothing; `None` when `check` refuses or another owner holds it.
    pub async fn reclaim_if<T, F>(
        gateway: InboxGateway,
        session: SessionId,
        check: F,
    ) -> Result<Option<(Self, T)>, SessionWriterError>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Option<T> + Send + 'static,
        T: Send + 'static,
    {
        let aggregate = AggregateId::Session(session.clone());
        let held = gateway
            .exclusive(move |inbox| inbox.store_mut().reclaim_held_writer_if(&aggregate, check))
            .await
            .map_err(|source| SessionWriterError::Unreachable {
                session: session.as_str().to_owned(),
                source,
            })?
            .map_err(|source| SessionWriterError::Refused {
                session: session.as_str().to_owned(),
                source,
            })?;
        Ok(held.map(|(writer, accepted)| {
            (
                Self {
                    gateway,
                    session,
                    writer,
                },
                accepted,
            )
        }))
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
