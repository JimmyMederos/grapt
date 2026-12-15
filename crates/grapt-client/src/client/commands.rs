//! Native composer commands share the selected-session client.
use super::prepared::{Accepted, Done, PreparedCall, Route, Step};
use super::*;

impl<C: Connection> Client<C> {
    /// Inspect the selected Session's last capture as a prepared step; never
    /// refresh instructions from disk. Settles as [`Done::Context`].
    pub fn prepare_instruction_context(&mut self) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let route = Route::new(
            Operation::Session(SessionOperation::InstructionInspect),
            Some(&session),
        );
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
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let body = crate::wire::encode_compact_with_instructions(None)?;
        let admitted = self.ingest(
            Operation::Session(SessionOperation::Compact),
            Some(&session),
            None,
            Some(body),
            None,
            None,
        )?;
        crate::wire::decode_compacted(&admitted)?;
        Ok(())
    }

    /// Build `/compact`. Optional instructions apply to this durable
    /// compaction request only.
    pub fn prepare_compact(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let route = Route {
            body: Some(crate::wire::encode_compact_with_instructions(instructions)?),
            ..Route::new(
                Operation::Session(SessionOperation::Compact),
                Some(&session),
            )
        };
        self.prepare_call(Step::Compact, route)
    }

    /// Build `/reconcile`: record nested tool runs lost with their process
    /// as unknown. It settles with how many were recorded.
    pub fn prepare_reconcile(&mut self) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let route = Route {
            body: Some(crate::wire::encode_reconcile()?),
            ..Route::new(
                Operation::Session(SessionOperation::Reconcile),
                Some(&session),
            )
        };
        self.prepare_call(Step::Reconcile, route)
    }

    /// Run `!command` once in `session`'s directory and wait for it to end.
    /// The command, its output and how it ended arrive as a durable Session
    /// row; the answer itself is an empty acknowledgement. Blocking: callers
    /// run it on a worker of its own, never on the command lane, so a
    /// permission reply for the command can still be sent.
    pub fn run_session_shell(
        &mut self,
        session: &SessionWireId,
        command: &str,
    ) -> Result<(), ClientError> {
        let body = crate::wire::encode_shell(command)?;
        self.ingest(
            Operation::Session(SessionOperation::Shell),
            Some(session),
            None,
            Some(body),
            None,
            None,
        )?;
        Ok(())
    }

    pub(super) fn accept_compact(
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        crate::wire::decode_compacted(&answer?)?;
        Ok(Accepted::Done(Done::Applied))
    }

    pub(super) fn accept_reconcile(
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let count = crate::wire::decode_reconciled(&answer?)?;
        Ok(Accepted::Done(Done::Reconciled(count)))
    }
}
