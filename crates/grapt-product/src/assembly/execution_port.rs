//! Adapt the live executor to the application's execution interface.
use crate::process_control::ShellStopError;
use grapt_api::SealedPrincipal;
use grapt_platform::PreparedProviderInputs;
use grapt_runtime::supervisor::BoxFuture;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{
    AgentId, ExecutionId, MessageId, ModelRef, OperationId, PhysicalAttemptId, ProjectId, SessionId,
};
use serde_json::{Map, Value};

use crate::backend_result::ExecutionFailure;
use crate::background_shell::KeptPrompt;
use crate::providers::{
    endpoint::LiveEndpoint, generation::Generation, limits::ProductionProviderLimits,
};
use crate::{
    execution::{LiveExecutor, PluginEffectError, TransientGenerationError},
    execution_port::{ExecutionPort, ExecutionPortError, ExecutionRequest},
    execution_types::{
        ProcessStopError, RunningWriteGrant, StopReason, TransientContext, UserShell,
        UserShellError,
    },
    session_status::ActiveExecutionError,
};

impl ExecutionPort for LiveExecutor {
    #[cfg(test)]
    fn executor_for_test(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn run(&self, request: ExecutionRequest) -> BoxFuture<'_, Result<(), ExecutionFailure>> {
        Box::pin(async move {
            let ExecutionRequest {
                started,
                wake,
                wake_completion,
                external_notice,
                inherited_spend,
                session,
                input,
                interrupted,
                principal,
                agent,
                execution,
            } = request;
            LiveExecutor::run(
                self,
                session,
                principal,
                agent,
                crate::execution::ExecutionStartup {
                    execution,
                    started,
                    wake: wake.ok_or_else(|| {
                        ExecutionFailure::Unpublished("production wake custody is absent".into())
                    })?,
                    wake_completion,
                    shutdown: interrupted,
                    input,
                    external_notice,
                    inherited_spend,
                },
            )
            .await
            .map(|_| ())
            .map_err(ExecutionFailure::from)
        })
    }

    fn active_spend_budget(&self, session: &SessionId) -> Option<grapt_runtime::SpendBudget> {
        LiveExecutor::active_spend_budget(self, session)
    }

    fn ended_spend_budget(&self, session: &SessionId) -> Option<grapt_runtime::SpendBudget> {
        LiveExecutor::ended_spend_budget(self, session)
    }

    fn waiting_for_input<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ExecutionPortError>> {
        Box::pin(async move {
            LiveExecutor::waiting_for_input(self, session)
                .await
                .map_err(|error| ExecutionPortError::Execution(Box::new(error)))
        })
    }

    fn close_terminals(&self, session: &SessionId) {
        LiveExecutor::close_terminals(self, session);
    }

    fn cancel_processes(&self, session: &SessionId) {
        LiveExecutor::cancel_processes(self, session);
    }

    fn stop_terminals<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ProcessStopError>> {
        Box::pin(self.stop_processes(session))
    }

    fn stop_background_shells<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ShellStopError>> {
        let owners = self.terminals().shell_owners();
        Box::pin(async move { owners.stop_detached(Some(session)).await })
    }

    fn keep_prompt_cached<'a>(
        &'a self,
        session: &'a SessionId,
        kept: &'a KeptPrompt,
    ) -> BoxFuture<'a, ()> {
        Box::pin(LiveExecutor::keep_prompt_cached(self, session, kept))
    }

    fn command_running(&self, session: &SessionId) -> bool {
        self.terminals().command_running(session)
    }

    fn commands_over(&self, session: &SessionId) -> bool {
        self.terminals().commands_over(session)
    }

    fn artifacts(&self) -> &FilesystemArtifactStore {
        LiveExecutor::artifacts(self)
    }

    fn session_target(
        &self,
        selected: Option<&Value>,
    ) -> Result<Option<ModelRef>, ExecutionPortError> {
        LiveExecutor::session_target(self, selected)
            .map(|target| Some(target.model_ref().clone()))
            .map_err(|error| ExecutionPortError::Execution(Box::new(error)))
    }

    fn cache_request_metadata(
        &self,
        session: &SessionId,
        attempt: &PhysicalAttemptId,
    ) -> Option<Value> {
        LiveExecutor::cache_request_metadata(self, session, attempt)
    }

    fn active_executions(&self) -> Vec<(SessionId, ExecutionId)> {
        LiveExecutor::active_executions(self)
    }

    fn promoted_by(&self, session: &SessionId, seq: u64) -> Option<ExecutionId> {
        LiveExecutor::promoted_by(self, session, seq)
    }

    fn queue_changed(&self, session: &SessionId) -> Result<(), crate::session_status::StatusError> {
        LiveExecutor::queue_changed(self, session)
    }

    #[cfg(test)]
    fn active_registry(&self) -> &crate::session_status::LiveActiveExecutions {
        LiveExecutor::active_registry(self)
    }

    fn interrupt(
        &self,
        session: &SessionId,
        execution: Option<&ExecutionId>,
    ) -> Result<Option<ExecutionId>, ActiveExecutionError> {
        self.interrupt_target(session, execution)
    }

    fn close<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), ExecutionPortError>> {
        // Closing the last window takes the same stop path as explicit stop.
        // The application separately sets the durable hold on subsequent wakes.
        Box::pin(async move {
            LiveExecutor::interrupt(self, session)
                .await
                .map(|_| ())
                .map_err(|error| ExecutionPortError::Execution(Box::new(error)))
        })
    }

    fn shutdown(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        reason: StopReason,
    ) -> Result<(), ExecutionPortError> {
        LiveExecutor::shutdown(self, session, execution, reason)
            .map_err(|error| ExecutionPortError::Execution(Box::new(error)))
    }

    fn stopped_at_time_limit(&self, session: &SessionId) -> bool {
        LiveExecutor::stopped_at_time_limit(self, session)
    }

    fn observe_abandoned(&self, session: &SessionId, execution: &ExecutionId) {
        LiveExecutor::observe_abandoned(self, session, execution);
    }

    fn invalidate_config(&self, session: &SessionId) {
        LiveExecutor::invalidate_config(self, session);
    }

    fn session_state_fields(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
    ) -> Map<String, Value> {
        LiveExecutor::session_state_fields(self, connection, session)
    }

    fn active_state_row(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
        execution: &ExecutionId,
        include_provider_waiting: bool,
    ) -> Value {
        LiveExecutor::active_state_row(
            self,
            connection,
            session,
            execution,
            include_provider_waiting,
        )
    }

    fn transient_generate(
        &self,
        session: SessionId,
        prompt: String,
        source: TransientContext,
    ) -> BoxFuture<'_, Result<String, ExecutionPortError>> {
        Box::pin(async move {
            LiveExecutor::transient_generate(self, session, prompt, source)
                .await
                .map_err(transient_port_error)
        })
    }

    fn plugin_shell_interpolation(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        command: String,
    ) -> BoxFuture<'_, Result<String, ExecutionPortError>> {
        Box::pin(async move {
            LiveExecutor::plugin_shell_interpolation(
                self, session, message, agent, principal, command,
            )
            .await
            .map_err(plugin_port_error)
        })
    }

    fn user_shell(
        &self,
        shell: UserShell,
    ) -> BoxFuture<'_, Result<grapt_session::shell::ShellResult, UserShellError>> {
        Box::pin(LiveExecutor::user_shell(self, shell))
    }

    fn plugin_integration_command(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        argv: Vec<String>,
    ) -> BoxFuture<'_, Result<String, ExecutionPortError>> {
        Box::pin(async move {
            LiveExecutor::plugin_integration_command(self, session, message, agent, principal, argv)
                .await
                .map_err(plugin_port_error)
        })
    }

    fn running_write_grants(
        &self,
        session: &SessionId,
    ) -> Result<Vec<RunningWriteGrant>, ExecutionPortError> {
        self.terminals()
            .running_write_grants(session)
            .map_err(|error| ExecutionPortError::Execution(Box::new(error)))
    }

    fn revoke_write_grant<'a>(
        &'a self,
        project: &'a ProjectId,
        session: Option<&'a SessionId>,
        resource: &'a str,
        operation: Option<&'a OperationId>,
    ) -> BoxFuture<'a, Result<(), ExecutionPortError>> {
        let terminals = self.terminals();
        Box::pin(async move {
            terminals
                .revoke_write_grant(project, session, resource, operation)
                .await
                .map_err(|error| ExecutionPortError::Execution(Box::new(error)))
        })
    }

    fn prepare_provider_generation(
        &self,
        inputs: PreparedProviderInputs,
        endpoint: &LiveEndpoint,
        limits: ProductionProviderLimits,
    ) -> Result<Generation, ExecutionPortError> {
        LiveExecutor::prepare_provider_generation(self, inputs, endpoint, limits)
            .map_err(|error| ExecutionPortError::Execution(Box::new(error)))
    }

    fn windows_sandbox_check(
        &self,
        root: &std::path::Path,
        service: &std::path::Path,
    ) -> crate::sandbox_worktree_config::WindowsSandboxCheck {
        match crate::tools::sandbox::windows_enabled(root, service) {
            Ok(true) => crate::sandbox_worktree_config::WindowsSandboxCheck::Enabled,
            Ok(false) => crate::sandbox_worktree_config::WindowsSandboxCheck::Disabled,
            Err(error) => {
                crate::sandbox_worktree_config::WindowsSandboxCheck::Unavailable(error.to_string())
            }
        }
    }
}

fn transient_port_error(error: TransientGenerationError) -> ExecutionPortError {
    match error {
        TransientGenerationError::Policy(error) => ExecutionPortError::Policy(error),
        error => ExecutionPortError::Execution(Box::new(error)),
    }
}

fn plugin_port_error(error: PluginEffectError) -> ExecutionPortError {
    match error {
        PluginEffectError::Policy(error) => ExecutionPortError::Policy(error),
        error => ExecutionPortError::Execution(Box::new(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;
    use crate::permission_preset::EffectivePolicyError;

    #[test]
    fn policy_ancestor_cause_survives_the_execution_port() -> Result<(), Box<dyn Error>> {
        let ancestor = || EffectivePolicyError::ancestor(rusqlite::Error::InvalidQuery);
        let errors = [
            transient_port_error(TransientGenerationError::Policy(ancestor())),
            plugin_port_error(PluginEffectError::Policy(ancestor())),
        ];
        for error in errors {
            assert_eq!(error.to_string(), ancestor().to_string());
            let source = error
                .source()
                .and_then(|source| source.downcast_ref::<EffectivePolicyError>())
                .ok_or("missing effective policy cause")?;
            assert!(source
                .source()
                .is_some_and(|cause| cause.is::<rusqlite::Error>()));
        }
        Ok(())
    }
}
