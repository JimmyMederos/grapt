//! Live execution operations the application can request without owning the executor.
use crate::process_control::ShellStopError;
use grapt_api::SealedPrincipal;
use grapt_engine::wake_custody::{WakeCompletion, WakeCustody};
use grapt_platform::PreparedProviderInputs;
use grapt_runtime::supervisor::BoxFuture;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{
    AgentId, ExecutionId, MessageId, ModelRef, OperationId, PhysicalAttemptId, ProjectId, SessionId,
};
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::backend_result::ExecutionFailure;
use crate::background_shell::KeptPrompt;
use crate::permission_preset::EffectivePolicyError;
use crate::providers::{
    endpoint::LiveEndpoint, generation::Generation, limits::ProductionProviderLimits,
};
use crate::stateengine::native_notice_fence::ExternalNoticeFence;
use crate::{
    execution_started::Started,
    execution_types::{
        ProcessStopError, RunningWriteGrant, StopReason, TransientContext, UserShell,
        UserShellError,
    },
    session_status::ActiveExecutionError,
};

pub(crate) struct ExecutionRequest {
    pub(crate) started: Started,
    pub(crate) wake: Option<WakeCustody>,
    pub(crate) wake_completion: Option<WakeCompletion>,
    pub(crate) external_notice: Option<ExternalNoticeFence>,
    pub(crate) inherited_spend: Option<grapt_runtime::SpendBudget>,
    pub(crate) session: SessionId,
    pub(crate) input: MessageId,
    pub(crate) interrupted: watch::Receiver<bool>,
    pub(crate) principal: SealedPrincipal,
    pub(crate) agent: grapt_types::AgentId,
    pub(crate) execution: ExecutionId,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExecutionPortError {
    #[error("{0}")]
    Policy(#[source] EffectivePolicyError),
    #[error("{0}")]
    Wake(#[from] grapt_engine::wake_custody::WakeError),
    #[error("{0}")]
    Execution(#[source] Box<dyn std::error::Error + Send + Sync>),
}

pub(crate) trait ExecutionPort: Send + Sync {
    #[cfg(test)]
    fn executor_for_test(&self) -> Option<&dyn std::any::Any> {
        None
    }

    fn run(&self, request: ExecutionRequest) -> BoxFuture<'_, Result<(), ExecutionFailure>>;
    fn active_spend_budget(&self, session: &SessionId) -> Option<grapt_runtime::SpendBudget>;
    /// What `session`'s last run spent from, while a child still does.
    fn ended_spend_budget(&self, session: &SessionId) -> Option<grapt_runtime::SpendBudget>;
    fn waiting_for_input<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ExecutionPortError>>;
    fn close_terminals(&self, session: &SessionId);
    fn cancel_processes(&self, session: &SessionId);
    fn stop_terminals<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ProcessStopError>>;
    /// Stop the commands `session` left running and wait for their trees.
    fn stop_background_shells<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ShellStopError>>;
    /// Keep the prompt a parked `session` stopped at cached while that pays.
    fn keep_prompt_cached<'a>(
        &'a self,
        session: &'a SessionId,
        kept: &'a KeptPrompt,
    ) -> BoxFuture<'a, ()>;
    /// Whether a command the model started for `session` is alive.
    fn command_running(&self, session: &SessionId) -> bool;
    /// Whether every such command is confirmed gone and has saved its end.
    fn commands_over(&self, session: &SessionId) -> bool;
    fn artifacts(&self) -> &FilesystemArtifactStore;
    fn session_target(
        &self,
        selected: Option<&Value>,
    ) -> Result<Option<ModelRef>, ExecutionPortError>;
    fn cache_request_metadata(
        &self,
        session: &SessionId,
        attempt: &PhysicalAttemptId,
    ) -> Option<Value>;
    fn active_executions(&self) -> Vec<(SessionId, ExecutionId)>;
    /// The running execution that promoted the input whose promotion is `seq`.
    fn promoted_by(&self, session: &SessionId, seq: u64) -> Option<ExecutionId>;
    /// Tell `session`'s viewers, and only them, that its queue changed
    /// without a promotion. Advisory: a viewer that misses it re-reads later.
    fn queue_changed(&self, session: &SessionId) -> Result<(), crate::session_status::StatusError>;
    /// The registry of running executions, so a test can stand in for a run.
    #[cfg(test)]
    fn active_registry(&self) -> &crate::session_status::LiveActiveExecutions;
    fn interrupt(
        &self,
        session: &SessionId,
        execution: Option<&ExecutionId>,
    ) -> Result<Option<ExecutionId>, ActiveExecutionError>;
    fn close<'a>(&'a self, session: &'a SessionId)
        -> BoxFuture<'a, Result<(), ExecutionPortError>>;
    fn shutdown(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        reason: StopReason,
    ) -> Result<(), ExecutionPortError>;
    /// Whether `session`'s running execution is stopping at its time limit.
    fn stopped_at_time_limit(&self, session: &SessionId) -> bool;
    fn observe_abandoned(&self, session: &SessionId, execution: &ExecutionId);
    fn invalidate_config(&self, session: &SessionId);
    fn session_state_fields(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
    ) -> Map<String, Value>;
    fn active_state_row(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
        execution: &ExecutionId,
        include_provider_waiting: bool,
    ) -> Value;
    fn transient_generate(
        &self,
        session: SessionId,
        prompt: String,
        source: TransientContext,
    ) -> BoxFuture<'_, Result<String, ExecutionPortError>>;
    fn plugin_shell_interpolation(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        command: String,
    ) -> BoxFuture<'_, Result<String, ExecutionPortError>>;
    /// Run a command a person typed, once, outside any turn.
    fn user_shell(
        &self,
        shell: UserShell,
    ) -> BoxFuture<'_, Result<grapt_session::shell::ShellResult, UserShellError>>;
    fn plugin_integration_command(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        argv: Vec<String>,
    ) -> BoxFuture<'_, Result<String, ExecutionPortError>>;
    fn running_write_grants(
        &self,
        session: &SessionId,
    ) -> Result<Vec<RunningWriteGrant>, ExecutionPortError>;
    fn revoke_write_grant<'a>(
        &'a self,
        project: &'a ProjectId,
        session: Option<&'a SessionId>,
        resource: &'a str,
        operation: Option<&'a OperationId>,
    ) -> BoxFuture<'a, Result<(), ExecutionPortError>>;
    fn prepare_provider_generation(
        &self,
        inputs: PreparedProviderInputs,
        endpoint: &LiveEndpoint,
        limits: ProductionProviderLimits,
    ) -> Result<Generation, ExecutionPortError>;
    fn windows_sandbox_check(
        &self,
        root: &std::path::Path,
        service: &std::path::Path,
    ) -> crate::sandbox_worktree_config::WindowsSandboxCheck;
}
