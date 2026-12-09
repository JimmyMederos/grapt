use grapt_api::SealedPrincipal;
use grapt_runtime::BoundedToolInput;
use grapt_types::{AgentId, IdAuthority, MessageId, SessionId, ToolCallId, ToolTerminalOutcome};
use std::path::Path;
use std::sync::Arc;

use super::{registry_location, LiveExecutor, LiveLocation, ToolRunnerContext};

use super::inbox_access::InboxAccessError;
use super::location::NoProvider;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum HookError {
    #[error("{0}")]
    Provider(#[from] NoProvider),
    #[error("{0}")]
    Record(#[from] InboxAccessError<grapt_runtime::SessionPortError>),
    #[error("{0}")]
    Child(#[from] InboxAccessError<grapt_session::subagent::service::SubagentError>),
    #[error("Session hook directory is unreadable: {0}")]
    Directory(#[source] std::io::Error),
    #[error("{0}")]
    Load(String),
    #[error("{0}")]
    Waiting(String),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ShellDescriptionError {
    #[error("{0}")]
    Provider(#[from] NoProvider),
    #[error("{0}")]
    Environment(String),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum PluginEffectError {
    #[error("ephemeral sessions do not support plugin execution")]
    Ephemeral,
    #[error("{0}")]
    Record(#[from] InboxAccessError<grapt_runtime::SessionPortError>),
    #[error("{0}")]
    Hooks(#[from] HookError),
    #[error("{0}")]
    Provider(#[from] NoProvider),
    #[error("Session tool directory is unreadable: {0}")]
    Directory(#[source] std::io::Error),
    #[error("Session tool directory is not a directory")]
    NotDirectory,
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
    #[error("{0}")]
    InputBound(#[from] grapt_runtime::ToolInputTooLarge),
    #[error("shell interpolation call identity is invalid")]
    InterpolationId,
    #[error("integration command call identity is invalid")]
    IntegrationId,
    #[error("{0}")]
    Policy(#[source] crate::dogfood::permission_preset::EffectivePolicyError),
    #[error("{0}")]
    Artifact(#[source] crate::dogfood::continuation::ArtifactReadError),
    #[error("{0}")]
    Output(#[source] crate::dogfood::tools::sandbox::CommandTextError),
    #[error("shell interpolation failed: {reason:?}: {detail}")]
    InterpolationFailed {
        reason: grapt_types::ToolFailureReason,
        detail: String,
    },
    #[error("shell interpolation cancelled by {0:?}")]
    InterpolationCancelled(grapt_types::InterruptionSource),
    #[error("shell interpolation result is missing")]
    InterpolationMissing,
    #[error("integration command produced no credential")]
    CredentialMissing,
    #[error(
        "integration command failed ({0:?}); its output is retained in the Session tool history"
    )]
    IntegrationFailed(grapt_types::ToolFailureReason),
    #[error("integration command cancelled by {0:?}")]
    IntegrationCancelled(grapt_types::InterruptionSource),
    #[error("integration command result is missing")]
    IntegrationMissing,
}

impl LiveLocation {
    pub(super) fn shell_description(
        &self,
        workspace: &Path,
    ) -> Result<String, ShellDescriptionError> {
        let credentials = self
            .provider_snapshot()?
            .targets
            .0
            .credential_environment_names()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let environment = super::super::tools::shell_environment::Environment::read(
            &self.service_root,
            workspace,
            &credentials,
        )
        .map_err(ShellDescriptionError::Environment)?;
        Ok(super::super::tools::exec_description(&environment))
    }

    pub(super) fn load_hooks(
        &self,
        workspace: &Path,
    ) -> Result<crate::dogfood::hooks::HookRuntime, HookError> {
        if self.ephemeral {
            return crate::dogfood::hooks::HookRuntime::load_ephemeral(
                workspace,
                &self.service_root,
            )
            .map_err(|error| HookError::Load(error.to_string()));
        }
        let credentials: Vec<String> = self
            .provider_snapshot()?
            .targets
            .0
            .credential_environment_names()
            .map(str::to_owned)
            .collect();
        crate::dogfood::hooks::HookRuntime::load(workspace, &self.service_root, &credentials)
            .map(|hooks| hooks.with_process_owner(self.terminals.shell_owners()))
            .map_err(|error| HookError::Load(error.to_string()))
    }
}

impl LiveExecutor {
    pub(in crate::dogfood) async fn waiting_for_input(
        &self,
        session: &SessionId,
    ) -> Result<(), HookError> {
        let record = self.location.access.record(session).await?;
        let root =
            std::fs::canonicalize(record.placement.directory()).map_err(HookError::Directory)?;
        let runtime =
            self.location
                .load_hooks(&root)?
                .with_notices(super::super::hooks::NoticeContext {
                    gateway: self.location.access.gateway(),
                    ids: Arc::clone(&self.ids),
                    clock: Arc::clone(&self.clock),
                    scope: grapt_session::notice::LifecycleHookScope::Session,
                });
        runtime
            .waiting_for_input(session, None)
            .await
            .map_err(|error| HookError::Waiting(error.to_string()))
    }

    fn plugin_hooks(
        &self,
        root: &Path,
        input: &MessageId,
    ) -> Result<Arc<crate::dogfood::hooks::HookRuntime>, HookError> {
        Ok(Arc::new(self.location.load_hooks(root)?.with_notices(
            super::super::hooks::NoticeContext {
                gateway: self.location.access.gateway(),
                ids: Arc::clone(&self.ids),
                clock: Arc::clone(&self.clock),
                scope: grapt_session::notice::LifecycleHookScope::Input(input.clone()),
            },
        )))
    }
    /// Execute one command-template shell interpolation through the same
    /// permission authority and bounded effect adapter used by provider tool
    /// calls. The caller supplies the eventual prompt message as the durable
    /// permission source; no plugin process receives child-process authority.
    pub(in crate::dogfood) async fn plugin_shell_interpolation(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        command: String,
    ) -> Result<String, PluginEffectError> {
        self.require_persistent_plugins()?;
        let record = self.location.access.record(&session).await?;
        let root = std::fs::canonicalize(record.placement.directory())
            .map_err(PluginEffectError::Directory)?;
        if !root.is_dir() {
            return Err(PluginEffectError::NotDirectory);
        }
        let hooks = self.plugin_hooks(&root, &message)?;
        let input =
            BoundedToolInput::new(serde_json::to_vec(&serde_json::json!({"command":command}))?)?;
        let call = ToolCallId::new(format!("call_{}", self.ids.mint().as_str()))
            .ok_or(PluginEffectError::InterpolationId)?;
        let policy = self.plugin_policy(&record)?;
        let runner = self
            .location
            .permission_runner(ToolRunnerContext {
                root,
                session,
                message,
                agent,
                principal,
                project: record.project,
                location: registry_location(&record.placement),
                approval_location: record.placement,
                policy,
                credential_environment: self
                    .location
                    .provider_snapshot()?
                    .targets
                    .0
                    .credential_environment_names()
                    .map(str::to_owned)
                    .collect(),
            })
            .with_hooks(hooks)
            .with_shadow_ledger(Arc::clone(&self.location.shadow));
        match runner
            .run_plugin_host_effect(call, super::super::tools::SHELL_TOOL.to_owned(), input)
            .await
        {
            ToolTerminalOutcome::Completed {
                output: Some(output),
            } => crate::dogfood::continuation::read_artifact_text(
                &self.location.tool_artifacts,
                output.reference(),
                output.disposition(),
                "command interpolation output",
            )
            .map_err(PluginEffectError::Artifact)
            .and_then(|text| {
                crate::dogfood::tools::sandbox::command_text(text.as_str())
                    .map_err(PluginEffectError::Output)
            }),
            ToolTerminalOutcome::Completed { output: None } => Ok(String::new()),
            ToolTerminalOutcome::Failed { reason, detail } => {
                let detail = detail
                    .as_ref()
                    .map(|output| {
                        crate::dogfood::continuation::read_artifact_text(
                            &self.location.tool_artifacts,
                            output.reference(),
                            output.disposition(),
                            "command interpolation failure",
                        )
                        .map(|text| text.as_str().to_owned())
                        .map_err(PluginEffectError::Artifact)
                    })
                    .transpose()?
                    .unwrap_or_default();
                Err(PluginEffectError::InterpolationFailed { reason, detail })
            }
            ToolTerminalOutcome::Cancelled { by } => {
                Err(PluginEffectError::InterpolationCancelled(by))
            }
            ToolTerminalOutcome::ResultMissing => Err(PluginEffectError::InterpolationMissing),
        }
    }

    /// Run one plugin integration command method's exact argv as a permission-
    /// governed, durably settled tool effect attributed to the requesting
    /// plugin call. The captured credential stays in the product artifact
    /// store; callers receive only the trimmed text or a reason without the
    /// command's output.
    pub(in crate::dogfood) async fn plugin_integration_command(
        &self,
        session: SessionId,
        message: MessageId,
        agent: AgentId,
        principal: SealedPrincipal,
        argv: Vec<String>,
    ) -> Result<String, PluginEffectError> {
        self.require_persistent_plugins()?;
        let record = self.location.access.record(&session).await?;
        let root = std::fs::canonicalize(record.placement.directory())
            .map_err(PluginEffectError::Directory)?;
        let hooks = self.plugin_hooks(&root, &message)?;
        let input = BoundedToolInput::new(serde_json::to_vec(&serde_json::json!({"argv": argv}))?)?;
        let call = ToolCallId::new(format!("call_{}", self.ids.mint().as_str()))
            .ok_or(PluginEffectError::IntegrationId)?;
        let policy = self.plugin_policy(&record)?;
        let runner = self
            .location
            .permission_runner(ToolRunnerContext {
                root,
                session,
                message,
                agent,
                principal,
                project: record.project,
                location: registry_location(&record.placement),
                approval_location: record.placement,
                policy,
                credential_environment: self
                    .location
                    .provider_snapshot()?
                    .targets
                    .0
                    .credential_environment_names()
                    .map(str::to_owned)
                    .collect(),
            })
            .with_hooks(hooks)
            .with_shadow_ledger(Arc::clone(&self.location.shadow));
        match runner
            .run_plugin_host_effect(
                call,
                super::super::tools::INTEGRATION_COMMAND_TOOL.to_owned(),
                input,
            )
            .await
        {
            ToolTerminalOutcome::Completed {
                output: Some(output),
            } => crate::dogfood::continuation::read_artifact_text(
                &self.location.tool_artifacts,
                output.reference(),
                output.disposition(),
                "integration command credential",
            )
            .map(|text| text.as_str().to_owned())
            .map_err(PluginEffectError::Artifact),
            ToolTerminalOutcome::Completed { output: None } => {
                Err(PluginEffectError::CredentialMissing)
            }
            ToolTerminalOutcome::Failed { reason, .. } => {
                Err(PluginEffectError::IntegrationFailed(reason))
            }
            ToolTerminalOutcome::Cancelled { by } => {
                Err(PluginEffectError::IntegrationCancelled(by))
            }
            ToolTerminalOutcome::ResultMissing => Err(PluginEffectError::IntegrationMissing),
        }
    }

    fn plugin_policy(
        &self,
        record: &grapt_session::SessionRecord,
    ) -> Result<crate::dogfood::permission_preset::ResolvedPolicy, PluginEffectError> {
        crate::dogfood::permission_preset::effective(&self.location.service_root, record, |id| {
            self.location
                .access
                .record_blocking(id)
                .map_err(crate::dogfood::permission_preset::EffectivePolicyError::ancestor)
        })
        .map_err(PluginEffectError::Policy)
    }

    fn require_persistent_plugins(&self) -> Result<(), PluginEffectError> {
        if self.location.ephemeral {
            return Err(PluginEffectError::Ephemeral);
        }
        Ok(())
    }
}
