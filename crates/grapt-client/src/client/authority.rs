//! Permission asks and forms: the two questions a run can stop to ask.
//!
//! Split from `client.rs` by SUBJECT when that file passed this workspace's
//! module ceiling. Every route, bound and refusal is unchanged.

use super::prepared::{Route, Step};
use super::*;

/// Open asks built and bounded, not yet published.
pub(super) struct PermissionCandidate {
    asks: Vec<PermissionAsk>,
    dropped: usize,
}

impl<C: Connection> Client<C> {
    /// Pending forms for the selected session.
    pub fn forms(&self) -> &[crate::wire::FormRow] {
        self.authority.forms()
    }

    /// Raise the hint to re-read the selected Session forms, stamping it.
    pub(super) fn raise_session_forms(&mut self, changed: bool) {
        if changed {
            self.reads.forms.session_dirty = true;
            self.reads.forms.session_hints = self.reads.forms.session_hints.wrapping_add(1);
        }
    }

    /// Consume the hint to re-read the open asks, raised when a session was
    /// installed without a list of its own. The host reads them on its
    /// periodic lane, whose answer an acknowledged reply fences out.
    pub fn take_permission_refresh(&mut self) -> bool {
        std::mem::take(&mut self.reads.permissions_stale)
    }

    /// Consume a coalesced hint to re-read the selected Session forms.
    pub fn take_session_form_refresh(&mut self) -> bool {
        std::mem::take(&mut self.reads.forms.session_dirty)
    }

    /// Re-read the selected session's OUTSTANDING forms.
    ///
    /// ## What this list is, and is not
    ///
    /// It is the set of questions still awaiting an answer, which includes
    /// SUSPENDED ones. It is not the set of forms that exist: a settled form
    /// leaves this list and stays readable by its own identity through
    /// [`Client::form_state`].
    ///
    /// Settlement used to be impossible here and the renderer said so. The
    /// accepted backend now serves all seven form routes, so the honest
    /// statement changed with it: [`Client::answer_form`] and
    /// [`Client::cancel_form`] settle a form through the canonical protocol,
    /// and the renderer no longer has an absence to explain.
    pub fn refresh_forms(&mut self) -> Result<(), ClientError> {
        let Some(session) = self.selected.clone() else {
            self.authority.clear_session_forms();
            self.reads.forms.session_dirty = false;
            return Ok(());
        };
        let bytes = self.ingest(
            Operation::Form(FormOperation::SessionList),
            Some(&session),
            None,
            None,
            None,
            None,
        )?;
        self.install_session_forms(&bytes)
    }

    /// Build `refresh_forms` as a prepared step. With no Session selected
    /// there is nothing to ask: the forms clear and it settles at once.
    pub fn prepare_forms_refresh(&mut self) -> Result<Accepted, ClientError> {
        let Some(session) = self.selected.clone() else {
            self.authority.clear_session_forms();
            self.reads.forms.session_dirty = false;
            return Ok(Accepted::Done(Done::Applied));
        };
        let route = Route::new(Operation::Form(FormOperation::SessionList), Some(&session));
        let hints = self.reads.forms.session_hints;
        self.prepare_call(Step::SessionForms(session.clone(), hints), route)
            .map(Accepted::Next)
    }

    /// Whether the selected Session's forms may have changed since they were
    /// last read: a hint raised after that read is still pending.
    pub fn session_forms_pending(&self) -> bool {
        self.reads.forms.session_dirty
    }

    /// Forms read for a Session no longer selected are refused, never
    /// installed: they say nothing about the Session now selected. Installed
    /// forms fence any older periodic snapshot; a hint raised after the read
    /// was issued is newer than its answer and stays pending.
    pub(super) fn accept_forms_refresh(
        &mut self,
        session: &SessionWireId,
        hints: u64,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        if self.selected.as_ref() != Some(session) {
            return Err(ClientError::InvalidInput(
                "The Session changed before its open forms were read; nothing was sent.",
            ));
        }
        let newer = self.reads.forms.session_hints != hints;
        self.install_session_forms(&bytes)?;
        self.reads.forms.session_dirty |= newer;
        self.acknowledged = self.acknowledged.wrapping_add(1);
        Ok(Accepted::Done(Done::Applied))
    }

    pub(super) fn install_session_forms(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        let forms = crate::wire::decode_session_forms(bytes)?;
        self.authority
            .set_session_forms(forms, self.bounds.max_retained_permissions);
        self.reads.forms.session_dirty = false;
        Ok(())
    }

    pub fn refresh_permissions(&mut self) -> Result<(), ClientError> {
        let bytes = self.ingest(
            Operation::Permission(PermissionOperation::RequestList),
            None,
            None,
            None,
            None,
            None,
        )?;
        self.accept_permissions(bytes)
    }

    /// Build `refresh_permissions` as a prepared step.
    pub fn prepare_permissions_refresh(&mut self) -> Result<PreparedCall, ClientError> {
        let route = Route::new(
            Operation::Permission(PermissionOperation::RequestList),
            None,
        );
        self.prepare_call(Step::Permissions, route)
    }

    pub(super) fn accept_permissions(&mut self, bytes: Vec<u8>) -> Result<(), ClientError> {
        let rows = crate::wire::decode_permissions(&bytes)?;
        self.accept_permission_rows(rows)
    }

    /// Replace the open asks with decoded rows, whichever response carried them.
    pub(super) fn accept_permission_rows(
        &mut self,
        rows: Vec<crate::wire::PermissionRow>,
    ) -> Result<(), ClientError> {
        let candidate = self.permission_candidate(rows, Vec::new());
        self.commit_permissions(candidate);
        Ok(())
    }

    /// The open asks `rows` would publish, then `kept` (asks retained from
    /// other sessions), within the bound, built without touching the client.
    pub(super) fn permission_candidate(
        &self,
        rows: Vec<crate::wire::PermissionRow>,
        kept: Vec<PermissionAsk>,
    ) -> PermissionCandidate {
        let mut dropped = self.diagnostics.permissions_dropped;
        let mut asks = Vec::new();
        for ask in rows.into_iter().map(ask).chain(kept) {
            if asks.len() >= self.bounds.max_retained_permissions {
                dropped = dropped.saturating_add(1);
                continue;
            }
            asks.push(ask);
        }
        PermissionCandidate { asks, dropped }
    }

    /// Publish a permission candidate; nothing here can fail.
    pub(super) fn commit_permissions(&mut self, candidate: PermissionCandidate) {
        self.authority.set_permissions(candidate.asks);
        self.diagnostics.permissions_dropped = candidate.dropped;
    }

    /// Answer one permission ask through the complete typed reply vocabulary,
    /// then re-read the open asks.
    pub fn reply_permission(
        &mut self,
        session: &SessionWireId,
        request_id: &PermissionWireId,
        choice: crate::wire::PermissionReplyChoice,
    ) -> Result<(), ClientError> {
        self.send_permission_reply(session, request_id, choice)?;
        self.refresh_permissions()
    }

    /// Answer one permission ask without re-reading. Separate so a caller can
    /// tell a refused answer from an accepted one whose re-read failed.
    pub fn send_permission_reply(
        &mut self,
        session: &SessionWireId,
        request_id: &PermissionWireId,
        choice: crate::wire::PermissionReplyChoice,
    ) -> Result<(), ClientError> {
        let body = crate::wire::encode_permission_reply(request_id, choice)?;
        self.ingest(
            Operation::Permission(PermissionOperation::SessionReply),
            Some(session),
            Some(request_id),
            Some(body),
            None,
            None,
        )?;
        // The send-only API does not re-list, but its acknowledged settlement
        // answers this ask.
        self.authority.settle_permission(session, request_id);
        Ok(())
    }

    /// Read one form's settlement state through the canonical route.
    ///
    /// Separate from the outstanding list because the two answer different
    /// questions. The list says what still needs an answer; this says what
    /// became of ONE form, including after it left the list. A client with only
    /// the list would have to infer "answered" from a disappearance, which is
    /// the same observation a cancel, a suspension-then-settle, or a dropped
    /// connection produces.
    pub fn form_state(
        &mut self,
        session: &SessionWireId,
        form: &crate::wire::FormWireId,
    ) -> Result<crate::wire::FormState, ClientError> {
        let bytes = self.ingest(
            Operation::Form(FormOperation::SessionState),
            Some(session),
            Some(form),
            None,
            None,
            None,
        )?;
        Ok(crate::wire::decode_form_state(&bytes)?)
    }

    /// Settle one form by answering it.
    ///
    /// A SUSPENDED form is answerable on exactly these terms — that is what
    /// makes suspension nonterminal rather than a slow cancel. Answering one
    /// settles the FORM; it does not resurrect the waiter that was lost with
    /// the process, and this client never claims it did.
    ///
    /// A second settlement is refused by the product with `409`, which arrives
    /// as [`ClientError::Status`] carrying that status rather than as a silent
    /// success. The caller is told it was too late instead of being shown an
    /// answer the product did not take.
    pub fn answer_form(
        &mut self,
        session: &SessionWireId,
        form: &crate::wire::FormWireId,
        answer: &std::collections::BTreeMap<String, crate::wire::FormValue>,
    ) -> Result<(), ClientError> {
        let body = crate::wire::encode_form_reply(answer)?;
        self.ingest(
            Operation::Form(FormOperation::SessionReply),
            Some(session),
            Some(form),
            Some(body),
            None,
            None,
        )?;
        self.refresh_forms()
    }

    /// Settle one form by declining it.
    ///
    /// Cancelling is a DECISION, and the only other one this client can make.
    /// Leaving a form unanswered is not a third outcome: it stays open.
    pub fn cancel_form(
        &mut self,
        session: &SessionWireId,
        form: &crate::wire::FormWireId,
    ) -> Result<(), ClientError> {
        self.ingest(
            Operation::Form(FormOperation::SessionCancel),
            Some(session),
            Some(form),
            None,
            None,
            None,
        )?;
        self.refresh_forms()
    }
}

/// One listed permission row as an open ask.
fn ask(row: crate::wire::PermissionRow) -> PermissionAsk {
    PermissionAsk {
        session_id: row.session_id,
        request_id: row.id,
        title: row.title,
        subtitle: row.subtitle,
        live: row.live,
        allow_always: row.allow_always,
        call: row.call,
        preview: row.preview,
    }
}
