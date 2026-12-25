//! Live implementation of `ProductToolPort`, bound during assembly above
//! `tools`, `history`, `followup`, `subagent`, and `continuation`.

use std::sync::{Arc, Weak};

use grapt_api::SealedPrincipal;
use grapt_runtime::supervisor::BoxFuture;
use grapt_runtime::ToolCancellation;
use grapt_session::inbox::InboxGateway;
use grapt_store::{artifact::FilesystemArtifactStore, EventStore};
use grapt_types::{AgentId, MessageId, SessionId, ToolCallId};

use crate::application::tool_seam::{
    FollowupToolError, HistorySnapshotRequest, ProductToolPort, ReadHistoryRequest, SpawnAgentTask,
    ToolPortError,
};
use crate::application::ServerApplication;
use crate::background_shell::BackgroundShell;

pub(super) struct LiveToolPort {
    application: Weak<ServerApplication>,
}

impl LiveToolPort {
    pub(super) fn new(application: Weak<ServerApplication>) -> Self {
        Self { application }
    }

    fn upgrade(&self) -> Result<Arc<ServerApplication>, ToolPortError> {
        self.application
            .upgrade()
            .ok_or(ToolPortError::ApplicationGone)
    }
}

impl ProductToolPort for LiveToolPort {
    fn read_history(
        &self,
        session: &SessionId,
        request: ReadHistoryRequest,
    ) -> Result<Vec<u8>, ToolPortError> {
        let application = self.upgrade()?;
        crate::history::read_tool::read(&application, session, request)
            .map_err(|error| ToolPortError::Failed(Box::new(error)))
    }

    fn submit_followup(
        &self,
        sender: &SessionId,
        target: &SessionId,
        principal: &SealedPrincipal,
        call: &ToolCallId,
        text: &str,
    ) -> Result<Vec<u8>, FollowupToolError> {
        let application = self
            .application
            .upgrade()
            .ok_or(FollowupToolError::ApplicationGone)?;
        crate::followup::submit(&application, sender, target, principal, call, text).map_err(
            |error| match error {
                crate::followup::SubmissionError::Refused(inner) => {
                    FollowupToolError::Refused(Box::new(inner))
                }
                crate::followup::SubmissionError::Unconfirmed(inner) => {
                    FollowupToolError::Unconfirmed(Box::new(inner))
                }
            },
        )
    }

    fn spawn_agent<'a>(
        &'a self,
        parent: &'a SessionId,
        agent: &'a AgentId,
        principal: &'a SealedPrincipal,
        call: &'a ToolCallId,
        task: &'a SpawnAgentTask,
        credential_environment: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>> {
        Box::pin(async move {
            let application = self.upgrade()?;
            crate::subagent::tool_ops::run_spawn(
                application,
                parent,
                agent,
                principal,
                call,
                task,
                credential_environment,
            )
            .await
            .map_err(|error| ToolPortError::Failed(Box::new(error)))
        })
    }

    fn delegate_subagent<'a>(
        &'a self,
        parent: &'a SessionId,
        agent: &'a AgentId,
        principal: &'a SealedPrincipal,
        call: &'a ToolCallId,
        task: crate::application::tool_seam::SubagentTask<'a>,
        cancellation: &'a ToolCancellation,
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>> {
        Box::pin(async move {
            let application = self.upgrade()?;
            crate::subagent::tool_ops::run_delegation(
                application,
                parent,
                agent,
                principal,
                call,
                task,
                cancellation,
            )
            .await
            .map_err(|error| ToolPortError::Failed(Box::new(error)))
        })
    }

    fn interrupt_agent(
        &self,
        parent: &SessionId,
        child: &SessionId,
    ) -> Result<Vec<u8>, ToolPortError> {
        let application = self.upgrade()?;
        crate::subagent::tool_ops::run_interrupt(&application, parent, child)
            .map_err(|error| ToolPortError::Failed(Box::new(error)))
    }

    fn progress_owner(
        &self,
        store: &EventStore,
        session: &SessionId,
        call: &ToolCallId,
    ) -> Option<(ToolCallId, MessageId)> {
        crate::continuation::progress::owner(store, session, call)
            .ok()
            .flatten()
    }

    fn history_snapshot<'a>(
        &'a self,
        gateway: &'a InboxGateway,
        artifacts: Arc<FilesystemArtifactStore>,
        request: HistorySnapshotRequest,
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>> {
        Box::pin(async move {
            crate::continuation::history_snapshot(
                gateway,
                artifacts,
                request.session,
                request.call,
                request.cursor,
                request.offset,
            )
            .await
            .map_err(|error| ToolPortError::Failed(Box::new(error)))
        })
    }

    fn wakes_for_shells<'a>(&'a self, session: &'a SessionId) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            match self.application.upgrade() {
                Some(application) => application.wakes_for_shells(session).await,
                None => false,
            }
        })
    }

    fn park_shell(&self, shell: BackgroundShell) -> Result<(), ToolPortError> {
        self.upgrade()?.park_shell(shell);
        Ok(())
    }
}
