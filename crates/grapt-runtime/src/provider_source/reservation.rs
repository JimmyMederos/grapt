//! One attempt's durable admission: its request facts, receipt and send permit,
//! committed in ONE transaction through the inbox gateway.
//!
//! A permit refusal rolls the reservation back with it. Split across two
//! transactions the reservation would already be durable when the permit
//! refused, and the Step's admission-refused terminal would commit over a
//! receipt nothing can resolve.

use std::sync::Arc;

use grapt_session::inbox::InboxGateway;
use grapt_store::gateway::{GatewayError, WriteFailure};
use grapt_store::{
    AggregateId, AttemptRecordCeiling, EventStore, FencedWriter, GovernedTransaction, ReserveInput,
    TerminalCoordinates, WriteError,
};
use grapt_types::{
    DurableAttemptReceipt, IdAuthority, PhysicalAttemptId, RequestSentMarker, SessionId,
    StepNumber, Timestamp,
};

use super::request_cache;
use crate::application::Clock;

/// Where one attempt's refusal is recorded when it billed nothing.
pub(super) struct UnbilledMark {
    pub(super) gateway: InboxGateway,
    pub(super) session: SessionId,
    pub(super) attempt: PhysicalAttemptId,
    pub(super) writer: FencedWriter,
}

impl UnbilledMark {
    /// Commit the mark before the refusal is reported, so a restart during the
    /// retry still reads it. A write that fails leaves the attempt's spend
    /// unknown, which only keeps a budgeted turn from resuming.
    pub(super) async fn record(self) {
        let Self {
            gateway,
            session,
            attempt,
            writer,
        } = self;
        let marked = gateway
            .write_full(move |tx| {
                EventStore::mark_attempt_unbilled_within(tx, &session, &attempt, writer)
            })
            .await;
        match marked {
            Ok(committed) => committed.notices.discard(),
            Err(error) => {
                grapt_tools::diagnostics::report(format!(
                    "a refused provider attempt could not be recorded as unbilled: {error}"
                ));
            }
        }
    }
}

/// Everything one admission writes, owned so it can run on the writer.
pub(super) struct Reservation {
    pub(super) session: SessionId,
    pub(super) attempt: PhysicalAttemptId,
    pub(super) step: StepNumber,
    pub(super) receipt: DurableAttemptReceipt,
    pub(super) terminal: TerminalCoordinates,
    pub(super) writer: FencedWriter,
    pub(super) ceiling: AttemptRecordCeiling,
    pub(super) context: Option<grapt_types::RequestContextIdentity>,
    pub(super) fingerprint: Option<grapt_types::request_cache::RequestCacheFingerprint>,
    pub(super) compiler_mode: Option<grapt_types::request_cache::ContextCompilerMode>,
    pub(super) operation_mail: Option<grapt_session::inbox::operation_mail::OperationMailBatch>,
    pub(super) ids: Arc<dyn IdAuthority + Send + Sync>,
    pub(super) clock: Arc<dyn Clock>,
}

/// Why an admission did not commit, told apart by what the store can know.
#[derive(Debug, thiserror::Error)]
pub(super) enum ReserveFailure {
    /// Nothing was committed.
    #[error("{0}")]
    Refused(#[source] ReservationWriteError),
    #[error("attempt transaction refused: {0}")]
    GatewayRefused(#[source] GatewayError),
    /// The admission may have committed: the answer cannot rule it out.
    #[error("attempt admission outcome unknown: {0}")]
    Unknown(#[source] GatewayError),
}

impl ReserveFailure {
    pub(super) fn nothing_committed(&self) -> bool {
        match self {
            Self::Refused(_) | Self::GatewayRefused(_) => true,
            Self::Unknown(_) => false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ReservationWriteError {
    #[error("{0}")]
    Cache(#[from] request_cache::RequestCacheError),
    #[error("{0}")]
    Context(#[from] RequestContextError),
    #[error("reserve refused: {0}")]
    Reserve(#[source] WriteError),
    #[error("send permit refused: {0}")]
    Permit(#[source] WriteError),
    #[error("agent mail capture refused: {0}")]
    Mail(#[source] grapt_session::inbox::operation_mail::OperationMailError),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RequestContextError {
    #[error("{0}")]
    Descriptor(#[from] grapt_store::compaction::CompactionError),
    #[error("request context has no committed descriptor")]
    MissingDescriptor,
    #[error("request context generation changed before admission")]
    StaleDescriptor,
    #[error("request context event identity invalid")]
    EventId(#[source] grapt_types::IdError),
    #[error("event version")]
    Version,
    #[error("{0}")]
    Append(#[from] WriteError),
}

/// Commit `reservation` with `Durability::Full`: it carries the send permit.
pub(super) async fn reserve(
    gateway: &InboxGateway,
    reservation: Reservation,
) -> Result<(), ReserveFailure> {
    match gateway.write_full(move |tx| reservation.write(tx)).await {
        Ok(committed) => {
            // No feed owner at this base: the committed carrier's named lossy
            // disposition.
            committed.notices.discard();
            Ok(())
        }
        Err(WriteFailure::Refused(detail)) => Err(ReserveFailure::Refused(detail)),
        Err(WriteFailure::Gateway(error)) if error.nothing_committed() => {
            Err(ReserveFailure::GatewayRefused(error))
        }
        Err(WriteFailure::Gateway(error)) => Err(ReserveFailure::Unknown(error)),
    }
}

impl Reservation {
    fn write(&self, tx: &GovernedTransaction<'_>) -> Result<(), ReservationWriteError> {
        let aggregate = AggregateId::Session(self.session.clone());
        let writer = self.writer;
        request_cache::record(
            tx,
            &aggregate,
            writer,
            self.ids.as_ref(),
            self.clock.as_ref(),
            grapt_store::event::request_cache::RequestCacheFact {
                attempt: self.attempt.clone(),
                step: self.step,
                fingerprint: self.fingerprint.clone(),
            },
            self.compiler_mode,
        )?;
        if let Some(context) = &self.context {
            self.record_request_context(tx, &aggregate, context)?;
        }
        EventStore::reserve_attempt_receipt_within(
            tx,
            &ReserveInput {
                receipt: &self.receipt,
                writer,
                terminal: &self.terminal,
                ceiling: self.ceiling,
            },
        )
        .map_err(ReservationWriteError::Reserve)?;
        let permit = RequestSentMarker::new(Timestamp::from_millis(self.clock.now_ms()));
        EventStore::permit_attempt_send_within(tx, &self.attempt, writer, self.ceiling, permit)
            .map_err(ReservationWriteError::Permit)?;
        if let Some(mail) = &self.operation_mail {
            mail.capture_within(
                tx,
                &self.attempt,
                self.step,
                writer,
                self.ceiling,
                self.clock.now_ms(),
            )
            .map_err(ReservationWriteError::Mail)?;
        }
        Ok(())
    }

    fn record_request_context(
        &self,
        tx: &GovernedTransaction<'_>,
        aggregate: &AggregateId,
        context: &grapt_types::RequestContextIdentity,
    ) -> Result<(), RequestContextError> {
        let current = grapt_store::compaction::latest_descriptor(tx, &self.session)?
            .ok_or(RequestContextError::MissingDescriptor)?;
        if current.0 != context.descriptor
            || current.2.target_window() != &context.window
            || current.2.target_epoch() != context.epoch
        {
            return Err(RequestContextError::StaleDescriptor);
        }
        let event = format!("evt_{}", self.ids.mint().as_str())
            .parse::<grapt_types::EventId>()
            .map_err(RequestContextError::EventId)?;
        let data = grapt_store::event::request_context::encode(context, &self.attempt, self.step);
        EventStore::append_within(
            tx,
            grapt_store::AppendInput {
                id: &event,
                aggregate: aggregate.clone(),
                writer: self.writer,
                kind_name: "session.request.context",
                version: grapt_types::EventVersion::new(1).ok_or(RequestContextError::Version)?,
                created_ms: self.clock.now_ms(),
                data: &data,
            },
            &mut [],
        )?;
        Ok(())
    }
}
