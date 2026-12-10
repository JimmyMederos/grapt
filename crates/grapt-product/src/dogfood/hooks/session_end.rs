//! Root Session hook attachments end with the existing service-owned driver.
//! This bounded registry retains hook snapshots, not execution or Session state.
use super::{Event, HookDispatchError, HookRuntime};
use grapt_types::SessionId;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_ATTACHMENTS: usize = 256;
const CLOSE_ALLOWANCE: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub(in crate::dogfood) struct SessionEnds {
    attached: Mutex<BTreeMap<SessionId, Arc<HookRuntime>>>,
    async_hooks: Arc<super::background::AsyncHookHandle>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionEndError {
    #[error("SessionEnd hooks exceeded the service's five-second allowance")]
    Timeout(#[source] tokio::time::error::Elapsed),
    #[error("{0}")]
    Hook(#[source] HookDispatchError),
}

#[derive(Debug, thiserror::Error)]
#[error("SessionEnd attachment limit of 256 reached; restart the service")]
pub(in crate::dogfood) struct AttachmentLimit;

impl SessionEnds {
    pub(in crate::dogfood) fn async_hooks(&self) -> Arc<super::background::AsyncHookHandle> {
        Arc::clone(&self.async_hooks)
    }

    pub(in crate::dogfood) fn remember(
        &self,
        session: &SessionId,
        runtime: &Arc<HookRuntime>,
    ) -> Result<(), AttachmentLimit> {
        let mut held = self
            .attached
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // The latest attached configuration also removes a revoked hook.
        if runtime.settings.commands(Event::SessionEnd).is_empty() {
            held.remove(session);
            return Ok(());
        }
        if held.len() >= MAX_ATTACHMENTS && !held.contains_key(session) {
            return Err(AttachmentLimit);
        }
        held.insert(session.clone(), Arc::clone(runtime));
        Ok(())
    }

    pub(in crate::dogfood) fn forget(&self, session: &SessionId) {
        self.attached
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(session);
    }

    pub(in crate::dogfood) async fn close(&self) -> Result<(), SessionEndError> {
        let attached = {
            let mut held = self
                .attached
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *held)
        };
        let outcome = tokio::time::timeout(CLOSE_ALLOWANCE, async {
            let mut failure = None;
            for (session, runtime) in attached {
                if let Err(reason) = runtime
                    .dispatch(Event::SessionEnd, &session, None, None, None)
                    .await
                {
                    failure.get_or_insert(SessionEndError::Hook(reason));
                }
            }
            failure.map_or(Ok(()), Err)
        })
        .await
        .map_err(SessionEndError::Timeout);
        self.async_hooks.shutdown().await;
        outcome?
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::dogfood::{
        catalog_config::{bounds, CatalogDocument},
        hooks::{Environment, HookSettings, NoticeContext},
        lifecycle::StopReason,
        prompt_driver::PromptMailbox,
    };
    use grapt_session::{inbox::InboxGatewayOwner, notice::LifecycleHookScope};
    use grapt_store::{AggregateId, EventStore, OsRandomIds, SystemClock, WriteError};
    use std::error::Error;

    #[tokio::test]
    async fn session_end_preserves_the_notice_write_error() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("events.sqlite");
        let owner = tokio::task::spawn_blocking(move || {
            InboxGatewayOwner::start(EventStore::open(&database, "0.0.1")?, Default::default())
                .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>)
        })
        .await?
        .map_err(|error| error.to_string())?;
        let session: SessionId = "ses_unfenced_hook".parse()?;
        let aggregate = AggregateId::Session(session.clone());
        let Err(expected) = owner
            .handle()
            .exclusive(move |inbox| inbox.store_mut().fencing_token(&aggregate))
            .await?
        else {
            return Err("the test store unexpectedly holds a writer fence".into());
        };
        let value = grapt_config::decode(
            br#"{"hook_commands":{"close":{"command":["/bin/sh","-c",":"]}},"hooks":{"SessionEnd":["close"]}}"#,
            bounds()?,
        )?;
        let settings = HookSettings::from_sources(&[CatalogDocument {
            directory: root.path().into(),
            source: "user.jsonc".into(),
            origin: grapt_plugin::PluginOrigin::UserGlobal,
            value: value.into_value(),
        }])?;
        let runtime = HookRuntime {
            settings,
            environment: Some(Environment::for_agent([], &[], &[])?),
            workspace: root.path().into(),
            notices: None,
            process_owner: None,
            async_hooks: Arc::new(crate::dogfood::hooks::background::AsyncHookHandle::default()),
        }
        .with_notices(NoticeContext {
            gateway: owner.handle(),
            ids: Arc::new(OsRandomIds::seed()?),
            clock: Arc::new(SystemClock),
            scope: LifecycleHookScope::Session,
        });
        let ends = Arc::new(SessionEnds::default());
        ends.remember(&session, &Arc::new(runtime))?;
        let (_mailbox, mut driver) = PromptMailbox::new();
        driver.attach_session_ends(ends);
        let shutdown = driver
            .run_until_shutdown(async { StopReason::ServiceStopped })
            .await;
        let _store = owner.close().await?;

        let failure = shutdown.err().ok_or("shutdown unexpectedly succeeded")?;
        assert_eq!(failure.to_string(), expected.to_string());
        let mut cause = failure.source();
        while let Some(source) = cause {
            if let Some(write) = source.downcast_ref::<WriteError>() {
                assert_eq!(
                    std::mem::discriminant(write),
                    std::mem::discriminant(&expected)
                );
                return Ok(());
            }
            cause = source.source();
        }
        Err("SessionEnd lost the underlying write error".into())
    }
}
