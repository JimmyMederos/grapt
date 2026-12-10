//! Settle the descriptor and announce its exact committed sequence.
use super::public_event::public_ended;
use super::*;

pub(super) struct DescriptorCommit {
    pub(super) session: SessionId,
    pub(super) event: EventId,
    pub(super) clock: Arc<dyn ClockAuthority + Send + Sync>,
    pub(super) descriptor: CompactionDescriptor,
    pub(super) previous_generation: Option<EventId>,
    pub(super) recent: grapt_api::wire::Utf16Text,
    pub(super) text: String,
    pub(super) hub: Arc<grapt_api::wire::DogfoodEventHub>,
}

impl DescriptorCommit {
    pub(super) fn record(
        self,
        inbox: &mut grapt_session::inbox::LentInbox<'_>,
    ) -> Result<(), DescriptorCommitError> {
        let Self {
            session,
            event,
            clock,
            descriptor,
            previous_generation,
            recent,
            text,
            hub,
        } = self;
        let aggregate = grapt_store::AggregateId::Session(session.clone());
        let held = inbox.store().held_writers();
        let tx = inbox
            .store_mut()
            .governed_transaction()
            .map_err(DescriptorCommitError::TransactionFailed)?;
        let current = grapt_store::compaction::latest_descriptor(&tx, &session)
            .map_err(DescriptorCommitError::UnreadableGeneration)?;
        if current.map(|(event, _, _)| event) != previous_generation {
            return Err(DescriptorCommitError::GenerationChanged);
        }
        let mut instructions = grapt_session::instruction::InstructionProjector;
        // A user-requested descriptor settles its pending request in the same
        // transaction; the inbox projector ignores every other trigger.
        let mut inbox_projector = grapt_session::inbox::InboxProjector;
        let created = clock.now().as_millis();
        let outcome = grapt_store::compaction::record(
            &tx,
            &event,
            held.token(&aggregate)
                .map_err(DescriptorCommitError::WriterTokenRefused)?,
            created,
            grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
            &mut [&mut instructions, &mut inbox_projector],
        )
        .map_err(DescriptorCommitError::DescriptorWriteFailed)?;
        let grapt_store::compaction::CompactionOutcome::Settled { seq } = outcome else {
            return Err(DescriptorCommitError::DescriptorRefused);
        };
        tx.commit()
            .map_err(DescriptorCommitError::CommitFailed)?
            .discard();
        // Commit before notify, and notify before releasing the store: the
        // live notice follows durable truth, and no later durable event of this
        // Session can be announced ahead of it, so live sequences never move
        // backwards. A subscriber that misses it re-reads history.
        match public_ended(&event, created, seq, &descriptor, &text, &recent) {
            Ok(notice) => {
                if let Err(error) = hub.publish(&notice) {
                    hub.invalidate_session_because(
                        &session,
                        &format!("compaction notice could not be published: {error}"),
                    );
                }
            }
            Err(error) => hub.invalidate_session_because(
                &session,
                &format!("compaction notice could not be projected: {error}"),
            ),
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DescriptorCommitError {
    #[error("{0}")]
    TransactionFailed(#[source] rusqlite::Error),
    #[error("{0}")]
    UnreadableGeneration(#[source] grapt_store::compaction::CompactionError),
    #[error("{0}")]
    WriterTokenRefused(#[source] grapt_store::WriteError),
    #[error("{0}")]
    DescriptorWriteFailed(#[source] grapt_store::compaction::CompactionError),
    #[error("{0}")]
    CommitFailed(#[source] rusqlite::Error),
    #[error("compaction source generation changed before commit")]
    GenerationChanged,
    #[error("a settled compaction descriptor was refused")]
    DescriptorRefused,
}
