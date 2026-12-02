//! Child lifecycle callbacks follow the existing owned execution, including failures.
use super::*;

impl LiveExecutor {
    pub(super) fn child_hooks(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
    ) -> Result<Option<Arc<super::super::hooks::HookRuntime>>, String> {
        if !self.location.access.is_child_blocking(session)? {
            return Ok(None);
        }
        let record = self.location.access.record_blocking(session)?;
        let root = std::fs::canonicalize(record.placement.directory())
            .map_err(|error| format!("Session hook directory is unreadable: {error}"))?;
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
