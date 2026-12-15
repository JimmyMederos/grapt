//! Read-only routes borrow one inbox for a whole projection: a pooled WAL
//! snapshot, or the writer's own inbox for a memory store, which has no
//! independent reader.
use super::{Inbox, ServerApplication};
use grapt_session::inbox::{
    AdmissionCoordinates, InboxError, LentInbox, PendingInput, PromotedMessage,
};
use grapt_store::EventStore;
use grapt_types::{MessageId, SessionId};
use std::cell::{RefCell, RefMut};

/// Read methods share the one inbox their projection holds. `'s` is the
/// writer's loan, for a projection that runs on the writer.
#[derive(Clone, Copy)]
pub(crate) struct ApplicationRead<'a, 's> {
    application: &'a ServerApplication,
    snapshot: Snapshot<'a, 's>,
}

#[derive(Clone, Copy)]
enum Snapshot<'a, 's> {
    Pinned(&'a RefCell<Inbox>),
    /// Lent by the writer thread for the length of one exclusive job.
    Lent(&'a RefCell<&'a mut LentInbox<'s>>),
}

impl<'a, 's> ApplicationRead<'a, 's> {
    pub(super) fn pinned(application: &'a ServerApplication, snapshot: &'a RefCell<Inbox>) -> Self {
        Self {
            application,
            snapshot: Snapshot::Pinned(snapshot),
        }
    }

    pub(super) fn lent(
        application: &'a ServerApplication,
        inbox: &'a RefCell<&'a mut LentInbox<'s>>,
    ) -> Self {
        Self {
            application,
            snapshot: Snapshot::Lent(inbox),
        }
    }

    pub(crate) fn inbox(&self) -> ReadInbox<'a, 's> {
        match self.snapshot {
            Snapshot::Pinned(snapshot) => ReadInbox::Pinned(snapshot.borrow_mut()),
            Snapshot::Lent(inbox) => ReadInbox::Lent(inbox.borrow_mut()),
        }
    }

    pub(crate) fn verify_session_carry_for_read(
        &self,
        session: &grapt_types::SessionId,
    ) -> Result<(), super::carry::CarryError> {
        self.verify_carry(session, super::carry::Depth::Structure)
    }

    pub(super) fn verify_carry(
        &self,
        session: &grapt_types::SessionId,
        depth: super::carry::Depth,
    ) -> Result<(), super::carry::CarryError> {
        self.application.store.verified_carries.check(
            |bounds| {
                grapt_store::session_content_refs(
                    self.inbox().store().connection(),
                    session,
                    &bounds,
                )
                .map_err(|source| super::carry::CarryError::Enumeration {
                    session: session.clone(),
                    source,
                })
            },
            self.application.executor.artifacts(),
            session,
            depth,
        )
    }

    pub(crate) fn get_record(
        &self,
        session: &grapt_types::SessionId,
    ) -> Result<grapt_session::SessionRecord, grapt_session::SessionStoreError> {
        self.get_record_checked(session)
    }

    pub(super) fn get_record_checked(
        &self,
        session: &SessionId,
    ) -> Result<grapt_session::SessionRecord, grapt_session::SessionStoreError> {
        let record = grapt_session::SessionStore::over(self.inbox().store()).record(session)?;
        if let Some(launch) = record.launch {
            self.application
                .coordination
                .remember_launch(session, launch);
        }
        Ok(record)
    }

    pub(crate) fn app(self) -> &'a ServerApplication {
        self.application
    }

    /// Whether this read runs on the writer's own store.
    pub(super) fn is_lent(self) -> bool {
        matches!(self.snapshot, Snapshot::Lent(_))
    }
}

/// The inbox a read holds, borrowed for one step of its projection. Its
/// reads answer the same on a pooled snapshot and on the writer's loan.
pub(crate) enum ReadInbox<'a, 's> {
    Pinned(RefMut<'a, Inbox>),
    Lent(RefMut<'a, &'a mut LentInbox<'s>>),
}

/// Run `$read` on whichever inbox `$held` holds.
macro_rules! on_inbox {
    ($held:expr, |$inbox:ident| $read:expr) => {
        match $held {
            ReadInbox::Pinned($inbox) => $read,
            ReadInbox::Lent($inbox) => $read,
        }
    };
}

impl ReadInbox<'_, '_> {
    pub(crate) fn store(&self) -> &EventStore {
        on_inbox!(self, |inbox| inbox.store())
    }

    /// A pooled snapshot's connection is read-only in the database; the
    /// writer's is lent only to read projections.
    pub(crate) fn store_mut(&mut self) -> &mut EventStore {
        on_inbox!(self, |inbox| inbox.store_mut())
    }

    pub(crate) fn pending_inputs(
        &self,
        session: &SessionId,
    ) -> Result<Vec<PendingInput>, InboxError> {
        on_inbox!(self, |inbox| inbox.pending_inputs(session))
    }

    pub(crate) fn pending_compaction(
        &self,
        session: &SessionId,
    ) -> Result<Option<grapt_session::inbox::PendingCompaction>, InboxError> {
        on_inbox!(self, |inbox| inbox.pending_compaction(session))
    }

    pub(crate) fn promoted_message_at(
        &self,
        session: &SessionId,
        sequence: grapt_types::EventSeq,
    ) -> Result<Option<PromotedMessage>, InboxError> {
        on_inbox!(self, |inbox| inbox.promoted_message_at(session, sequence))
    }

    pub(crate) fn admission_coordinate_page(
        &self,
        session: &SessionId,
        inputs: &[MessageId],
    ) -> Result<Vec<AdmissionCoordinates>, InboxError> {
        on_inbox!(self, |inbox| inbox
            .admission_coordinate_page(session, inputs))
    }
}
