//! Live execution operations the application can request without owning the executor.
use grapt_api::SealedPrincipal;
use grapt_platform::PreparedProviderInputs;
use grapt_runtime::supervisor::BoxFuture;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{
    AgentId, ExecutionId, MessageId, ModelRef, OperationId, PhysicalAttemptId, ProjectId, SessionId,
};
use serde_json::{Map, Value};
use tokio::sync::watch;

use super::{
    backend_result::ExecutionFailure,
    execution_started::Started,
    execution_types::{ProcessStopError, RunningWriteGrant, StopReason, TransientContext},
    session_status::ActiveExecutionError,
    wake_custody::{WakeCompletion, WakeCustody},
};
use crate::permission_preset::EffectivePolicyError;
use crate::providers::{
    endpoint::LiveEndpoint, generation::Generation, limits::ProductionProviderLimits,
};
use crate::stateengine::native_notice_fence::ExternalNoticeFence;

#[allow(
    missing_debug_implementations,
    reason = "the execution request carries an opaque authenticated principal"
)]
pub(crate) struct ExecutionRequest {
    pub(super) started: Started,
    pub(super) wake: Option<WakeCustody>,
    pub(super) wake_completion: Option<WakeCompletion>,
    pub(super) external_notice: Option<ExternalNoticeFence>,
    pub(super) inherited_spend: Option<grapt_runtime::SpendBudget>,
    pub(super) session: SessionId,
    pub(super) input: MessageId,
    pub(super) interrupted: watch::Receiver<bool>,
    pub(super) principal: SealedPrincipal,
    pub(super) agent: grapt_types::AgentId,
    pub(super) execution: ExecutionId,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExecutionPortError {
    #[error("{0}")]
    Policy(#[source] EffectivePolicyError),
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
    fn waiting_for_input<'a>(&'a self, session: &'a SessionId)
        -> BoxFuture<'a, Result<(), String>>;
    fn close_terminals(&self, session: &SessionId);
    fn cancel_processes(&self, session: &SessionId);
    fn stop_terminals<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ProcessStopError>>;
    fn artifacts(&self) -> &FilesystemArtifactStore;
    fn session_target(&self, selected: Option<&Value>) -> Result<Option<ModelRef>, String>;
    fn cache_request_metadata(
        &self,
        session: &SessionId,
        attempt: &PhysicalAttemptId,
    ) -> Option<Value>;
    fn active_executions(&self) -> Vec<(SessionId, ExecutionId)>;
    fn interrupt(
        &self,
        session: &SessionId,
        execution: Option<&ExecutionId>,
    ) -> Result<Option<ExecutionId>, ActiveExecutionError>;
    fn close<'a>(&'a self, session: &'a SessionId) -> BoxFuture<'a, Result<(), String>>;
    fn shutdown(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        reason: StopReason,
    ) -> Result<(), String>;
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
        shell: super::execution::UserShell,
    ) -> BoxFuture<'_, Result<grapt_session::shell::ShellResult, super::execution::UserShellError>>;
    fn plugin_integration_command(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        argv: Vec<String>,
    ) -> BoxFuture<'_, Result<String, ExecutionPortError>>;
    fn running_write_grants(&self, session: &SessionId) -> Result<Vec<RunningWriteGrant>, String>;
    fn revoke_write_grant<'a>(
        &'a self,
        project: &'a ProjectId,
        session: Option<&'a SessionId>,
        resource: &'a str,
        operation: Option<&'a OperationId>,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn prepare_provider_generation(
        &self,
        inputs: PreparedProviderInputs,
        endpoint: &LiveEndpoint,
        limits: ProductionProviderLimits,
    ) -> Result<Generation, String>;
}
