//! Commit sandbox worktree notices before asking clients to reconcile.
use std::sync::Arc;

use grapt_api::DogfoodEventHub;
use grapt_session::inbox::InboxGateway;
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{DeterministicAuthorities, SessionId};

#[derive(Debug, thiserror::Error)]
pub(crate) enum SandboxWorktreeNoticeError {
    #[error("sandbox notice store is unavailable: {0}")]
    StoreUnavailable(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Notice(#[from] grapt_session::notice::NoticeError),
}

#[derive(Clone, Debug)]
pub(crate) struct SandboxWorktreeNotices {
    gateway: InboxGateway,
    clock: Arc<SystemClock>,
    ids: Arc<OsRandomIds>,
    hub: Arc<DogfoodEventHub>,
}

impl SandboxWorktreeNotices {
    pub(crate) fn new(
        gateway: InboxGateway,
        clock: Arc<SystemClock>,
        ids: Arc<OsRandomIds>,
        hub: Arc<DogfoodEventHub>,
    ) -> Self {
        Self {
            gateway,
            clock,
            ids,
            hub,
        }
    }

    pub(crate) async fn record(
        &self,
        session: &SessionId,
        warning: Option<String>,
    ) -> Result<(), SandboxWorktreeNoticeError> {
        let clock = Arc::clone(&self.clock);
        let ids = Arc::clone(&self.ids);
        let notice_session = session.clone();
        let changed = self
            .gateway
            .exclusive(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                grapt_session::notice::record_sandbox_worktree_config(
                    inbox.store_mut(),
                    &authorities,
                    &notice_session,
                    warning.as_deref(),
                )
                .map(|notice| notice.is_some())
            })
            .await
            .map_err(SandboxWorktreeNoticeError::StoreUnavailable)??;
        if changed {
            self.hub.reconcile_because(
                grapt_api::ReconcileReason::UnpublishedAdvisoryNotice,
                &format!("session {session}: sandbox worktree config notice changed"),
            );
        }
        Ok(())
    }
}
