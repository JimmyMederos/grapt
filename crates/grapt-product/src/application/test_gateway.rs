//! A live inbox gateway over a fixture store: the writer thread and reader
//! pool fixtures share, as the application does.
use grapt_session::inbox::{InboxGateway, InboxGatewayOwner, LentInbox};
use grapt_store::EventStore;

pub(crate) struct TestGateway {
    owner: InboxGatewayOwner,
}

impl TestGateway {
    pub(crate) fn start(store: EventStore) -> Result<Self, String> {
        InboxGatewayOwner::start(store, grapt_store::gateway::GatewayConfig::default())
            .map(|owner| Self { owner })
            .map_err(|error| error.to_string())
    }

    pub(crate) fn gateway(&self) -> InboxGateway {
        self.owner.handle()
    }

    /// Run `work` on the writer and wait for it.
    pub(crate) fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut LentInbox<'_>) -> R + Send + 'static,
    ) -> Result<R, String> {
        let gateway = self.gateway();
        super::read_projection::blocking(|| gateway.exclusive_blocking(work))
            .map_err(|error| error.to_string())
    }
}
