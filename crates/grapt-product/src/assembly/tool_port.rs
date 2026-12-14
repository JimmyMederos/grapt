//! Live implementation of `ProductToolPort`, bound during assembly above
//! `tools`, `history`, `followup`, and `subagent`.

use std::sync::{Arc, Weak};

use grapt_api::SealedPrincipal;
use grapt_runtime::supervisor::BoxFuture;
use grapt_runtime::ToolCancellation;
use grapt_types::{AgentId, SessionId, ToolCallId};

use crate::application::tool_seam::{
    FollowupToolError, ProductToolPort, ReadHistoryRequest, SpawnAgentTask, ToolPortError,
};
use crate::application::ServerApplication;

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
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>> {
        Box::pin(async move {
            let application = self.upgrade()?;
            crate::subagent::tool_ops::run_spawn(application, parent, agent, principal, call, task)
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
        task: &'a str,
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
}
