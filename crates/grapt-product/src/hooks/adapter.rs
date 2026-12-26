//! Product-side bridge from `grapt_extensions::hooks` pure configuration and
//! turn lifecycle planning to the process-owning `HookRuntime`.
use std::path::Path;

use grapt_extensions::hooks::config::{Event, HookSettings, HookSettingsError};
use grapt_extensions::hooks::plan::{
    dispatch_waiting_for_input, HookDispatcher, HookFuture, StopBlockReason,
};
use grapt_extensions::{CatalogEnvironment, CatalogSources};
use grapt_session::notice::LifecycleHookScope;
use grapt_types::{SessionId, ToolCallId};

use super::{HookDispatchError, HookRuntime};

pub(crate) type LifecyclePlan = grapt_extensions::hooks::plan::LifecyclePlan<HookRuntime>;

pub(crate) fn load_settings(
    workspace: &Path,
    service: &Path,
) -> Result<HookSettings, HookSettingsError> {
    let environment = CatalogEnvironment::read(service)?;
    let sources = CatalogSources::read(workspace, environment)?;
    let project = crate::locations::repository_root(&sources.directory)
        .map_err(|error| grapt_extensions::claude_plugin::CatalogError::Project(error.to_string()))?
        .unwrap_or(&sources.directory);
    HookSettings::from_catalog(&sources, project)
}

pub(crate) fn settings_from_catalog(
    sources: &CatalogSources,
) -> Result<HookSettings, grapt_extensions::claude_plugin::CatalogError> {
    let project = crate::locations::repository_root(&sources.directory)
        .map_err(|error| grapt_extensions::claude_plugin::CatalogError::Project(error.to_string()))?
        .unwrap_or(&sources.directory);
    HookSettings::from_catalog(sources, project)
        .map_err(|error| grapt_extensions::claude_plugin::CatalogError::from(error.to_string()))
}

impl StopBlockReason for HookDispatchError {
    fn stop_block_reason(&self) -> Option<String> {
        Self::stop_block_reason(self)
    }
}

impl HookDispatcher for HookRuntime {
    type Error = HookDispatchError;

    fn fire_event<'a>(
        &'a self,
        event: Event,
        session: &'a SessionId,
        question: Option<(&'a str, &'a ToolCallId)>,
    ) -> HookFuture<'a, Result<Vec<String>, Self::Error>> {
        Box::pin(self.fire(event, session, question))
    }

    fn dispatch_stop<'a>(
        &'a self,
        session: &'a SessionId,
        stop_hook_active: bool,
    ) -> HookFuture<'a, Result<(), Self::Error>> {
        Box::pin(async move {
            self.dispatch_stop(session, stop_hook_active).await?;
            Ok(())
        })
    }

    fn notify<'a>(&'a self, session: &'a SessionId) -> HookFuture<'a, Result<(), Self::Error>> {
        Box::pin(async move {
            self.dispatch(Event::Notification, session, None, None, None)
                .await?;
            Ok(())
        })
    }
}

impl HookRuntime {
    /// True when any configured `PreToolUse` or `PermissionRequest` hook
    /// matches `read` / `read_lines` (or the `Read` lens alias), so unattended
    /// compaction rehydration must skip live file reads.
    pub(crate) fn gates_tool_read(&self) -> bool {
        [Event::PreToolUse, Event::PermissionRequest]
            .into_iter()
            .any(|event| {
                self.matches_tool(event, "read", Some("Read"))
                    || self.matches_tool(event, "read_lines", Some("Read"))
            })
    }

    /// Whether [`Self::fire_tool`] would run any hook for this call; when
    /// false, firing `event` is a no-op.
    pub(crate) fn matches_tool(&self, event: Event, tool: &str, alias: Option<&str>) -> bool {
        self.settings
            .commands(event)
            .iter()
            .any(|hook| hook.matches(Some(tool), alias))
    }

    pub(crate) async fn waiting_for_input(
        &self,
        session: &SessionId,
        question: Option<(&str, &ToolCallId)>,
    ) -> Result<(), HookDispatchError> {
        let mut runtime = self.clone();
        if let Some(context) = &mut runtime.notices {
            context.scope = LifecycleHookScope::Session;
        }
        dispatch_waiting_for_input(&runtime, session, question).await
    }
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod plan_tests;
