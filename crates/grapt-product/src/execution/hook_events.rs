//! Session and child lifecycle callbacks follow their owned execution.
use super::plugin::HookError;
use super::*;
use crate::agent_definitions::effective_policy as effective;
use crate::permission_preset::EffectivePolicyError;
use grapt_session::notice::LifecycleHookScope;

impl LiveExecutor {
    pub(super) async fn child_hooks(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
    ) -> Result<Option<Arc<crate::hooks::HookRuntime>>, HookError> {
        if !self.location.access.is_child(session).await? {
            return Ok(None);
        }
        self.mode_hooks(session, LifecycleHookScope::Execution(execution.clone()))
            .await
            .map(|hooks| hooks.map(Arc::new))
    }

    pub(super) async fn mode_hooks(
        &self,
        session: &SessionId,
        scope: LifecycleHookScope,
    ) -> Result<Option<crate::hooks::HookRuntime>, HookError> {
        let record = self.location.access.record(session).await?;
        let location = Arc::clone(&self.location);
        let notices = crate::hooks::NoticeContext {
            gateway: location.access.gateway(),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
            scope,
        };
        tokio::task::spawn_blocking(move || {
            let policy = effective(&location.service_root, &record, |id| {
                location
                    .access
                    .ancestor_blocking(id)
                    .map_err(EffectivePolicyError::ancestor)
            })?;
            if policy.mode == grapt_types::SessionMode::Plan {
                return Ok(None);
            }
            let root = std::fs::canonicalize(record.placement.directory())
                .map_err(HookError::Directory)?;
            Ok(Some(location.load_hooks(&root)?.with_notices(notices)))
        })
        .await?
    }
}
