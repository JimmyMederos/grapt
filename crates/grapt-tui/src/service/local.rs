//! A service this process serves itself: both connections of an attachment
//! reach its [`LocalHost`] in process, and no socket is opened.
use grapt_api::LocalHost;
use grapt_client::client::{ResumeToken, StreamBinding};
use grapt_client::{
    BasicCredential, Connection, FramePoll, LocalConnection, TransportError, WatchedSessions,
};

use super::{AttachError, Attached, Cancel, Commands, Events, Limits, Service};

/// Attachments to one in-process host, under one credential. Each attachment
/// names the product the host's health route reports, so a launch that
/// expected another refuses it.
#[derive(Debug)]
pub struct LocalService {
    host: LocalHost,
    credential: BasicCredential,
}

impl LocalService {
    pub fn new(host: LocalHost, credential: BasicCredential) -> Self {
        Self { host, credential }
    }

    fn connection(&self, bounds: grapt_client::Bounds) -> LocalConnection {
        LocalConnection::new(self.host.clone(), self.credential.clone(), bounds)
    }
}

impl Service for LocalService {
    fn cancellable_attachment(&self) -> bool {
        true
    }

    fn cancel_interface(&self) {
        self.host.cancel_routes();
    }

    fn attach(&self, limits: Limits) -> Result<Attached, AttachError> {
        let mut commands = self.connection(limits.commands);
        let health = commands.product_health()?;
        commands.pin_product(health.clone());
        let mut events = self.connection(limits.events);
        events.pin_product(health.clone());
        Ok(Attached {
            commands: Box::new(commands),
            events: Box::new(events),
            health,
        })
    }
}

impl Commands for LocalConnection {
    fn peer(&self) -> Result<Box<dyn Commands>, TransportError> {
        Ok(Box::new(LocalConnection::peer(self)))
    }

    fn verify_pinned(&self) -> Result<(), TransportError> {
        self.verify_pinned_product()
    }
}

impl Events for LocalConnection {
    fn adopt_watched(&mut self, watched: WatchedSessions) {
        LocalConnection::adopt_watched(self, watched);
    }

    fn resume_from(&mut self, token: Option<ResumeToken>) {
        Connection::resume_from(self, token);
    }

    fn subscribe(&mut self) {
        Connection::resubscribe(self);
    }

    fn subscribed(&self) -> bool {
        Connection::subscribed(self)
    }

    fn refusal(&mut self) -> Option<TransportError> {
        Connection::poll_frame(self).err()
    }

    fn stream_binding(&self) -> Option<StreamBinding> {
        Connection::stream_binding(self)
    }

    fn wait_frame(&mut self) -> Result<FramePoll, TransportError> {
        LocalConnection::wait_frame(self)
    }

    fn cancellation(&self) -> Result<Option<Cancel>, TransportError> {
        Ok(self
            .stream_cancellation()
            .map(|cancel| Box::new(cancel) as Cancel))
    }
}
