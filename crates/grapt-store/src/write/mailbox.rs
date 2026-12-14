//! `EventStore` facades for local and remote seat mailbox operations.
//! Kept under `write` so `mailbox` stays acyclic below `EventStore`.

use super::{AppendInput, Appended, EventStore, FencedWriter, WriteError};
use crate::attempt_receipt::AttemptRecordCeiling;
use crate::event::mail_presented::MailPresented;
use crate::event::mail_progress::MailPageRecorded;
use crate::event::AggregateId;
use crate::mailbox;
use crate::mailbox::remote::presentation::{self, MailBindingExpectation};
use crate::mailbox::remote::progress::{self, MailProgressPage, PreparedMailPage, RecordMailPage};
use crate::mailbox::remote::recent::{self, RemoteMailboxRecentPage};
use crate::mailbox::remote::wake::{self, RemoteMailRecentWakeScan, RemoteMailWakeScan};
use crate::mailbox::remote::{
    self, HistoryRows, RemoteMailboxAdmission, RemoteMailboxCheckpointPage, RemoteMailboxInput,
    RemoteMailboxPage, RemoteMailboxRecord, RemoteMailboxScope,
};
use crate::persistence::governed::GovernedTransaction;
use grapt_types::remote_mail::ack::DeliveryAdmissionAck;
use grapt_types::remote_mail::progress::MailTransportVersion;
use grapt_types::remote_mail::SecondaryProjectionState;
use grapt_types::{
    EventSeq, MailboxAdmissionSeq, MailboxCursor, MailboxMessageId, SessionId, StepNumber,
};

impl EventStore {
    /// Builds the open-row and delivery-debt indexes. The service runs this
    /// after readiness, never at open: on a large store the first index build
    /// reads the whole table, which outlasted the launch window. Every read
    /// works without them; SQLite picks them up once they exist.
    pub fn build_mailbox_scan_indexes(&mut self) -> Result<(), WriteError> {
        let tx = self.governed_transaction()?;
        mailbox::build_scan_indexes_within(&tx)?;
        tx.commit()?.discard();
        Ok(())
    }

    /// Commit message and exact delivery debt together, before any remote ACK.
    pub fn admit_remote_mailbox(
        &mut self,
        expected: &RemoteMailboxScope,
        input: &RemoteMailboxInput,
    ) -> Result<RemoteMailboxAdmission, WriteError> {
        let tx = self.governed_transaction()?;
        let result = Self::admit_remote_mailbox_within(&tx, expected, input)?;
        tx.commit()?.discard();
        Ok(result)
    }

    pub fn admit_remote_mailbox_within(
        tx: &GovernedTransaction<'_>,
        expected: &RemoteMailboxScope,
        input: &RemoteMailboxInput,
    ) -> Result<RemoteMailboxAdmission, WriteError> {
        remote::admit_remote_mailbox_within(tx, expected, input)
    }

    /// Caller supplies the strict port's witnessed success with original coordinates.
    pub fn settle_remote_mailbox_delivery(
        &mut self,
        expected: &RemoteMailboxScope,
        ack: &DeliveryAdmissionAck,
        projection: Option<SecondaryProjectionState>,
    ) -> Result<(), WriteError> {
        let tx = self.governed_transaction()?;
        Self::settle_remote_mailbox_delivery_within(&tx, expected, ack, projection)?;
        tx.commit()?.discard();
        Ok(())
    }

    pub fn settle_remote_mailbox_delivery_within(
        tx: &GovernedTransaction<'_>,
        expected: &RemoteMailboxScope,
        ack: &DeliveryAdmissionAck,
        projection: Option<SecondaryProjectionState>,
    ) -> Result<(), WriteError> {
        remote::settle_remote_mailbox_delivery_within(tx, expected, ack, projection)
    }

    pub fn consume_remote_mailbox(
        &mut self,
        expected: &RemoteMailboxScope,
        id: &MailboxMessageId,
    ) -> Result<(), WriteError> {
        let tx = self.governed_transaction()?;
        Self::consume_remote_mailbox_within(&tx, expected, id)?;
        tx.commit()?.discard();
        Ok(())
    }

    /// Compose consumption with the existing conversation/window commit.
    /// Handler acceptance alone is not a durable notification receipt.
    pub fn consume_remote_mailbox_within(
        tx: &GovernedTransaction<'_>,
        expected: &RemoteMailboxScope,
        id: &MailboxMessageId,
    ) -> Result<mailbox::MailboxConsumed, WriteError> {
        remote::consume_remote_mailbox_within(tx, expected, id)
    }

    pub fn read_remote_mailbox(
        &self,
        expected: &RemoteMailboxScope,
        after: MailboxCursor,
        limit: usize,
        max_bytes: usize,
    ) -> Result<RemoteMailboxPage, WriteError> {
        remote::read_remote_mailbox(self.connection(), expected, after, limit, max_bytes)
    }

    /// Read all verified origins on this exact authenticated recipient's floor.
    /// Row origin remains part of durable identity and original ACK coordinates.
    pub fn read_remote_mailbox_for_binding(
        &self,
        binding: &RemoteMailboxScope,
        after: MailboxCursor,
        limit: usize,
        max_bytes: usize,
    ) -> Result<RemoteMailboxPage, WriteError> {
        remote::read_remote_mailbox_for_binding(self.connection(), binding, after, limit, max_bytes)
    }

    /// The same oldest-first page over the rows `rows` names. Only `All` and
    /// `Debt` are hash-verified; a candidate from `Open` or `Scan` is re-read
    /// in full by whatever acknowledges, settles or captures it.
    pub fn read_remote_mailbox_for_binding_rows(
        &self,
        binding: &RemoteMailboxScope,
        after: MailboxCursor,
        limit: usize,
        max_bytes: usize,
        rows: HistoryRows,
    ) -> Result<RemoteMailboxPage, WriteError> {
        remote::read_remote_mailbox_for_binding_rows(
            self.connection(),
            binding,
            after,
            limit,
            max_bytes,
            rows,
        )
    }

    /// Only a settled prefix is resumable; an earlier outstanding row blocks it.
    pub fn remote_mailbox_checkpoint_page(
        &self,
        expected: &RemoteMailboxScope,
        before: Option<MailboxAdmissionSeq>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<RemoteMailboxCheckpointPage, WriteError> {
        remote::remote_mailbox_checkpoint_page(
            self.connection(),
            expected,
            before,
            limit,
            max_bytes,
        )
    }

    /// A resumable cursor covers the settled prefix of every origin on the
    /// receiving binding, while retaining each row's original source cursor.
    pub fn remote_mailbox_checkpoint_page_for_binding(
        &self,
        binding: &RemoteMailboxScope,
        before: Option<MailboxAdmissionSeq>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<RemoteMailboxCheckpointPage, WriteError> {
        remote::remote_mailbox_checkpoint_page_for_binding(
            self.connection(),
            binding,
            before,
            limit,
            max_bytes,
        )
    }

    /// Exact bounded read, including consumed history. Missing is a refusal.
    pub fn remote_mailbox_message(
        &self,
        expected: &RemoteMailboxScope,
        id: &MailboxMessageId,
    ) -> Result<RemoteMailboxRecord, WriteError> {
        presentation::remote_mailbox_message(self.connection(), expected, id)
    }

    /// Rebuild the original presentation from one canonical body per message.
    /// Current source attention/archive do not rewrite a captured conversation.
    pub fn remote_mail_presentation(
        &self,
        expected: &RemoteMailboxScope,
        presentation: &MailPresented,
    ) -> Result<Vec<RemoteMailboxRecord>, WriteError> {
        presentation::remote_mail_presentation(self.connection(), expected, presentation)
    }

    pub fn remote_mail_presentation_within(
        tx: &GovernedTransaction<'_>,
        expected: &RemoteMailboxScope,
        presentation: &MailPresented,
    ) -> Result<Vec<RemoteMailboxRecord>, WriteError> {
        presentation::remote_mail_presentation(tx, expected, presentation)
    }

    pub fn remote_mail_presentations_for_step(
        &self,
        session: &SessionId,
        step: StepNumber,
    ) -> Result<Vec<MailPresented>, WriteError> {
        presentation::remote_mail_presentations_for_step(self.connection(), session, step)
    }

    pub fn remote_mail_presentations_for_step_within(
        tx: &GovernedTransaction<'_>,
        session: &SessionId,
        step: StepNumber,
    ) -> Result<Vec<MailPresented>, WriteError> {
        presentation::remote_mail_presentations_for_step(tx, session, step)
    }

    /// The caller's existing reservation/permit transaction owns the commit.
    /// No async work, schema change, new mailbox or provider effect occurs here.
    pub fn append_remote_mail_presentation_within(
        tx: &GovernedTransaction<'_>,
        expected: &RemoteMailboxScope,
        binding: &MailBindingExpectation,
        input: AppendInput<'_>,
        ceiling: AttemptRecordCeiling,
    ) -> Result<Appended, WriteError> {
        presentation::prepare_and_consume_presentation_within(
            tx, expected, binding, &input, ceiling,
        )?;
        crate::persistence::append::captured_mail_within(tx, input)
    }

    /// Explicit election before page writes. The protocol context never adopts
    /// legacy rows or another transport's ACK debt by guessing a cursor prefix.
    pub fn prepare_remote_mail_progress(
        &mut self,
        scope: &RemoteMailboxScope,
        protocol: MailTransportVersion,
    ) -> Result<(), WriteError> {
        let id = progress::validate_mail_progress_context(self.connection(), scope, protocol)?;
        self.elect_writer(&AggregateId::Mail(id))?;
        Ok(())
    }

    /// A v1 runtime must not send v2 original ACK coordinates through v1.
    pub fn require_v1_mail_context(&self, scope: &RemoteMailboxScope) -> Result<(), WriteError> {
        progress::require_v1_mail_context(self.connection(), scope)
    }

    pub fn record_remote_mail_page(
        &mut self,
        input: RecordMailPage<'_>,
    ) -> Result<Vec<DeliveryAdmissionAck>, WriteError> {
        let aggregate = AggregateId::Mail(
            progress::stream_id(input.scope, input.protocol)
                .map_err(|e| WriteError::remote_mailbox(e.to_string()))?,
        );
        let writer = self.fencing_token(&aggregate)?;
        let tx = self.governed_transaction()?;
        let result = Self::record_remote_mail_page_within(&tx, input, writer)?;
        tx.commit()?.discard();
        Ok(result)
    }

    pub fn record_remote_mail_page_within(
        tx: &GovernedTransaction<'_>,
        input: RecordMailPage<'_>,
        writer: FencedWriter,
    ) -> Result<Vec<DeliveryAdmissionAck>, WriteError> {
        match progress::prepare_mail_page_within(tx, input, writer)? {
            PreparedMailPage::Duplicate(acks) => Ok(acks),
            PreparedMailPage::Append {
                acks,
                event,
                aggregate,
                version,
                created_ms,
                data,
            } => {
                Self::append_mail_progress_within(
                    tx,
                    AppendInput {
                        id: &event,
                        aggregate,
                        writer,
                        kind_name: "mail.page.recorded",
                        version,
                        created_ms,
                        data: &data,
                    },
                )?;
                Ok(acks)
            }
        }
    }

    /// One complete local page fact, never an unbounded restart census.
    pub fn remote_mail_progress_page(
        &self,
        scope: &RemoteMailboxScope,
        protocol: MailTransportVersion,
        after: Option<EventSeq>,
        max_entries: u32,
        max_bytes: usize,
    ) -> Result<Option<MailProgressPage>, WriteError> {
        progress::remote_mail_progress_page(
            self.connection(),
            scope,
            protocol,
            after,
            max_entries,
            max_bytes,
        )
    }

    pub fn remote_mail_progress_acks(
        &self,
        scope: &RemoteMailboxScope,
        fact: &MailPageRecorded,
    ) -> Result<Vec<DeliveryAdmissionAck>, WriteError> {
        progress::remote_mail_progress_acks(self.connection(), scope, fact)
    }

    pub fn read_recent_remote_mailbox_for_binding(
        &self,
        expected: &RemoteMailboxScope,
        before: Option<MailboxAdmissionSeq>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<RemoteMailboxRecentPage, WriteError> {
        recent::read_recent_remote_mailbox_for_binding(
            self.connection(),
            expected,
            before,
            limit,
            max_bytes,
        )
    }

    /// The same newest-first page over unconsumed rows only, for a scan that
    /// selects wake candidates. Consumed history is never read or decoded,
    /// and the candidates it returns are not hash-verified here: a claim
    /// re-reads every selected row with full verification before consuming it.
    pub fn read_recent_open_remote_mailbox_for_binding(
        &self,
        expected: &RemoteMailboxScope,
        before: Option<MailboxAdmissionSeq>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<RemoteMailboxRecentPage, WriteError> {
        recent::read_recent_open_remote_mailbox_for_binding(
            self.connection(),
            expected,
            before,
            limit,
            max_bytes,
        )
    }

    /// The newest-first page over the rows `rows` names. A candidate read
    /// without re-hashing is re-read in full by whatever acts on it.
    pub fn read_recent_remote_mailbox_for_binding_rows(
        &self,
        expected: &RemoteMailboxScope,
        before: Option<MailboxAdmissionSeq>,
        limit: usize,
        max_bytes: usize,
        rows: HistoryRows,
    ) -> Result<RemoteMailboxRecentPage, WriteError> {
        recent::read_recent_remote_mailbox_for_binding_rows(
            self.connection(),
            expected,
            before,
            limit,
            max_bytes,
            rows,
        )
    }

    /// The same newest-first page, reading only rows strictly above `floor`.
    pub fn read_recent_remote_mailbox_above(
        &self,
        expected: &RemoteMailboxScope,
        before: Option<MailboxAdmissionSeq>,
        floor: MailboxCursor,
        limit: usize,
        max_bytes: usize,
        rows: HistoryRows,
    ) -> Result<RemoteMailboxRecentPage, WriteError> {
        recent::read_recent_remote_mailbox_above(
            self.connection(),
            expected,
            before,
            floor,
            limit,
            max_bytes,
            rows,
        )
    }

    /// Select at most one existing mailbox page. The service retains `after`
    /// while skipping quiet/consumed prefixes; a source change starts a rescan.
    pub fn prepare_remote_mail_wake(
        &self,
        session: &SessionId,
        scope: &RemoteMailboxScope,
        binding: MailBindingExpectation,
        after: MailboxCursor,
    ) -> Result<RemoteMailWakeScan, WriteError> {
        wake::prepare_remote_mail_wake(self.connection(), session, scope, binding, after)
    }

    /// Current settled work can be admitted while unrelated original ACK debt remains.
    /// Atomic claim consumption still verifies every selected message's receipt.
    pub fn prepare_recent_remote_mail_wake(
        &self,
        session: &SessionId,
        scope: &RemoteMailboxScope,
        binding: MailBindingExpectation,
        before: Option<MailboxAdmissionSeq>,
        floor: MailboxCursor,
    ) -> Result<RemoteMailRecentWakeScan, WriteError> {
        wake::prepare_recent_remote_mail_wake(
            self.connection(),
            session,
            scope,
            binding,
            before,
            floor,
        )
    }
}
