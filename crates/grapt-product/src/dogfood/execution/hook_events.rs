//! Child lifecycle callbacks follow the existing owned execution, including failures.
use super::plugin::HookError;
use super::*;

impl LiveExecutor {
    pub(super) fn child_hooks(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
    ) -> Result<Option<Arc<crate::dogfood::hooks::HookRuntime>>, HookError> {
        if !self.location.access.is_child_blocking(session)? {
            return Ok(None);
        }
        let record = self.location.access.record_blocking(session)?;
        use crate::dogfood::permission_preset::{effective, EffectivePolicyError};
        let policy = effective(&self.location.service_root, &record, |id| {
            self.location
                .access
                .record_blocking(id)
                .map_err(EffectivePolicyError::ancestor)
        })?;
        if policy.mode == grapt_types::SessionMode::Plan {
            return Ok(None);
        }
        let root =
            std::fs::canonicalize(record.placement.directory()).map_err(HookError::Directory)?;
        Ok(Some(Arc::new(
            self.location
                .load_hooks(&root)?
                .with_notices(super::super::hooks::NoticeContext {
                    gateway: self.location.access.gateway(),
                    ids: Arc::clone(&self.ids),
                    clock: Arc::clone(&self.clock),
                    scope: grapt_session::notice::LifecycleHookScope::Execution(execution.clone()),
                }),
        )))
    }
}
