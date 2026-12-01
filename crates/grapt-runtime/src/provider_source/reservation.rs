//! One attempt's durable admission: its request facts, receipt and send permit,
//! committed in ONE transaction through the inbox gateway.
//!
//! A permit refusal rolls the reservation back with it. Split across two
//! transactions the reservation would already be durable when the permit
//! refused, and the Step's admission-refused terminal would commit over a
//! receipt nothing can resolve.

use std::sync::Arc;

use grapt_inbox::InboxGateway;
use grapt_store::gateway::WriteFailure;
use grapt_store::{
    AggregateId, AttemptRecordCeiling, EventStore, FencedWriter, GovernedTransaction, ReserveInput,
    TerminalCoordinates,
};
use grapt_types::{
    DurableAttemptReceipt, IdAuthority, PhysicalAttemptId, RequestSentMarker, SessionId,
    StepNumber, Timestamp,
};

use super::request_cache;
use crate::application::Clock;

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
    pub(super) native_mail: Option<crate::mailbox::remote::NativeMailBatch>,
    pub(super) operation_mail: Option<grapt_inbox::operation_mail::OperationMailBatch>,
    pub(super) ids: Arc<dyn IdAuthority + Send + Sync>,
    pub(super) clock: Arc<dyn Clock>,
}

/// Why an admission did not commit, told apart by what the store can know.
pub(super) enum ReserveFailure {
    /// Nothing was committed.
    Refused(String),
    /// The admission may have committed: the answer cannot rule it out.
    Unknown(String),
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
        Err(WriteFailure::Gateway(error)) if error.nothing_committed() => Err(
            ReserveFailure::Refused(format!("attempt transaction refused: {error}")),
        ),
        Err(WriteFailure::Gateway(error)) => Err(ReserveFailure::Unknown(format!(
            "attempt admission outcome unknown: {error}"
        ))),
    }
}

impl Reservation {
    fn write(&self, tx: &GovernedTransaction<'_>) -> Result<(), String> {
        let aggregate = AggregateId::Session(self.session.clone());
        let writer = self.writer;
        request_cache::record(
            tx,
            &aggregate,
            writer,
            self.ids.as_ref(),
            self.clock.as_ref(),
            grapt_event::request_cache::RequestCacheFact {
                attempt: self.attempt.clone(),
                step: self.step,
                fingerprint: self.fingerprint.clone(),
            },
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
        .map_err(|error| format!("reserve refused: {error}"))?;
        let permit = RequestSentMarker::new(Timestamp::from_millis(self.clock.now_ms()));
        EventStore::permit_attempt_send_within(tx, &self.attempt, writer, self.ceiling, permit)
            .map_err(|error| format!("send permit refused: {error}"))?;
        if let Some(mail) = &self.native_mail {
            self.capture_mail(tx, aggregate, mail)?;
        }
        if let Some(mail) = &self.operation_mail {
            mail.capture_within(
                tx,
                &self.attempt,
                self.step,
                writer,
                self.ceiling,
                self.clock.now_ms(),
            )
            .map_err(|error| format!("agent mail capture refused: {error}"))?;
        }
        Ok(())
    }

    fn record_request_context(
        &self,
        tx: &GovernedTransaction<'_>,
        aggregate: &AggregateId,
        context: &grapt_types::RequestContextIdentity,
    ) -> Result<(), String> {
        let current = grapt_store::compaction::latest_descriptor(tx, &self.session)
            .map_err(|error| error.to_string())?
            .ok_or("request context has no committed descriptor")?;
        if current.0 != context.descriptor
            || current.2.target_window() != &context.window
            || current.2.target_epoch() != context.epoch
        {
            return Err("request context generation changed before admission".to_owned());
        }
        let event = format!("evt_{}", self.ids.mint().as_str())
            .parse::<grapt_types::EventId>()
            .map_err(|_| "request context event identity invalid")?;
        let data = grapt_event::request_context::encode(context, &self.attempt, self.step);
        EventStore::append_within(
            tx,
            grapt_store::AppendInput {
                id: &event,
                aggregate: aggregate.clone(),
                writer: self.writer,
                kind_name: "session.request.context",
                version: grapt_types::EventVersion::new(1).ok_or("event version")?,
                created_ms: self.clock.now_ms(),
                data: &data,
            },
            &mut [],
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn capture_mail(
        &self,
        tx: &GovernedTransaction<'_>,
        aggregate: AggregateId,
        mail: &crate::mailbox::remote::NativeMailBatch,
    ) -> Result<(), String> {
        let event = format!("evt_{}", self.ids.mint().as_str())
            .parse::<grapt_types::EventId>()
            .map_err(|_| "mail presentation event identity invalid")?;
        let data = mail
            .presentation(&self.attempt, self.step)
            .map_err(|error| error.to_string())?
            .encode();
        mail.capture_within(
            tx,
            grapt_store::AppendInput {
                id: &event,
                aggregate,
                writer: self.writer,
                kind_name: "session.mail.presented",
                version: grapt_types::EventVersion::new(1).ok_or("event version")?,
                created_ms: self.clock.now_ms(),
                data: &data,
            },
            self.ceiling,
        )
        .map_err(|error| format!("mail capture refused: {error}"))?;
        Ok(())
    }
}
