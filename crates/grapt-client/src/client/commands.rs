//! Native composer commands share the selected-session client.
use super::prepared::{Accepted, Done, PreparedCall, Route, Step};
use super::*;

impl<C: Connection> Client<C> {
    /// Inspect the selected Session's last capture as a prepared step; never
    /// refresh instructions from disk. Settles as [`Done::Context`].
    pub fn prepare_instruction_context(&mut self) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let route = Route::new(Operation::InstructionInspect, Some(&session));
        self.prepare_call(Step::Context(session.clone()), route)
    }

    /// The capture belongs to the Session it was read for: refused if the
    /// selection has moved since.
    pub(super) fn accept_context(
        &mut self,
        session: &SessionWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let lines = crate::wire::decode_instruction_context(&answer?)?;
        if self.selected.as_ref() != Some(session) {
            return Err(ClientError::InvalidInput(
                "The Session changed before its context was read; run /context again.",
            ));
        }
        Ok(Accepted::Done(Done::Context(lines)))
    }

    /// Save the selected Session name; picker refresh is a separate read.
    pub fn rename(&mut self, title: &str) -> Result<(), ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        self.rename_session(&session, title)
    }

    /// Admit compaction; it runs before the next message.
    pub fn compact(&mut self) -> Result<(), ClientError> {
        self.compact_with_instructions(None)
    }

    /// Optional instructions apply to this durable compaction request only.
    pub fn compact_with_instructions(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<(), ClientError> {
        let Some(session) = self.selected.clone() else {
            return Err(ClientError::NoSelection);
        };
        let body = crate::wire::encode_compact_with_instructions(instructions)?;
        let admitted = self.ingest(
            Operation::SessionCompact,
            Some(&session),
            None,
            Some(body),
            None,
            None,
        )?;
        crate::wire::decode_compacted(&admitted)?;
        Ok(())
    }

    /// Record nested tool runs lost with their process as unknown; how many.
    pub fn reconcile_effects(&mut self) -> Result<u64, ClientError> {
        let Some(session) = self.selected.clone() else {
            return Err(ClientError::NoSelection);
        };
        let body = crate::wire::encode_reconcile()?;
        let reconciled = self.ingest(
            Operation::SessionReconcile,
            Some(&session),
            None,
            Some(body),
            None,
            None,
        )?;
        Ok(crate::wire::decode_reconciled(&reconciled)?)
    }
}
