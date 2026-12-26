//! How the interface reaches its service.
//!
//! An attachment is two connections: one for commands and one for the event
//! stream, which a dedicated reader blocks on. The interface opens one at
//! start and another for each replacement, and never names the transport
//! that carries them. A profile's published endpoint over HTTP is the
//! default; a host that serves the API in its own process injects a
//! [`Service`] instead, such as [`LocalService`], and everything above the
//! connections is unchanged.
use std::fmt;

use grapt_api::ProductHealth;
use grapt_client::client::{ResumeToken, StreamBinding};
use grapt_client::{
    Bounds, Connection, FramePoll, HttpConnection, Transport, TransportError, WatchedSessions,
    WireRequest, WireResponse,
};

#[cfg(test)]
mod chunked_tests;
mod local;
pub use local::LocalService;

/// A guard whose drop interrupts a blocked [`Events::wait_frame`], from any
/// thread. Holding it keeps the stream readable.
pub type Cancel = Box<dyn fmt::Debug + Send>;

/// Events the event connection may hold unread. The stream is read by its
/// own thread, so it can buffer far more than one protocol pump takes.
pub const EVENT_BACKLOG: usize = 1_024;

pub use crate::record::RecordError;

/// Why an attachment was refused before any request was sent on it.
#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    #[error("{0}")]
    Record(#[from] RecordError),
    #[error("invalid readiness receipt")]
    InvalidReceipt(#[source] serde_json::Error),
    #[error("incompatible readiness receipt")]
    IncompatibleReceipt,
    #[error("invalid product identity")]
    InvalidIdentity(#[source] grapt_api::ProductHealthError),
    #[error("invalid profile credential")]
    MalformedCredential,
    #[error("invalid profile credential")]
    InvalidCredential(#[source] grapt_client::HttpError),
    #[error("{0}")]
    Endpoint(#[from] grapt_client::HttpError),
    #[error("profile endpoint must be loopback")]
    NotLoopback,
    #[error("{0}")]
    Transport(#[from] TransportError),
    #[error("readiness changed during attachment")]
    ReadinessChanged,
    #[error("ready service differs from the launcher-selected product")]
    OtherProduct,
}

impl AttachError {
    /// Whether a first attachment failed only because the service is still
    /// starting: its receipt or credential is not published yet, nothing
    /// accepts the connection yet, it answered that it is not ready, or it
    /// republished during the attachment. A damaged receipt has a separate
    /// visible refusal while awaiting republication. Identity, credential and
    /// version refusals and a request sent but never answered are final.
    pub fn startup_pending(&self) -> bool {
        match self {
            Self::Record(RecordError::Io(error)) => error.kind() == std::io::ErrorKind::NotFound,
            Self::ReadinessChanged => true,
            Self::Transport(TransportError::Io { reason }) => !is_terminal_product_refusal(reason),
            Self::Transport(error) => error.is_transient(),
            Self::Record(RecordError::TooLarge)
            | Self::InvalidReceipt(_)
            | Self::IncompatibleReceipt
            | Self::InvalidIdentity(_)
            | Self::MalformedCredential
            | Self::InvalidCredential(_)
            | Self::Endpoint(_)
            | Self::NotLoopback
            | Self::OtherProduct => false,
        }
    }
}

/// Opens attachments to one service.
pub trait Service: Send + Sync + fmt::Debug {
    /// Open one verified attachment. Blocking: called off the terminal thread.
    fn attach(&self, limits: Limits) -> Result<Attached, AttachError>;

    /// Release outstanding calls owned by this interface before joining
    /// its protocol thread. Shared external services need no teardown.
    fn cancel_interface(&self) {}

    /// Whether cancellation guarantees that a blocked initial attachment
    /// will return, so the terminal can safely join it even on forced quit.
    fn cancellable_attachment(&self) -> bool {
        false
    }
}

/// The bounds each connection of one attachment is opened with.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub commands: Bounds,
    pub events: Bounds,
}

impl Limits {
    /// `commands` for the command connection, with the event connection
    /// allowed the [`EVENT_BACKLOG`].
    pub fn new(commands: Bounds) -> Self {
        Self {
            commands,
            events: Bounds {
                max_pending_events: EVENT_BACKLOG,
                ..commands
            },
        }
    }
}

/// One attachment's two connections, and the product they verified. The
/// interface refuses an attachment whose product is not the one launched.
#[derive(Debug)]
pub struct Attached {
    pub commands: Box<dyn Commands>,
    pub events: Box<dyn Events>,
    pub health: ProductHealth,
}

/// The command connection of an attachment.
pub trait Commands: Connection + Send {
    /// An independent command connection to the same service, so a slow
    /// command never holds another.
    fn peer(&self) -> Result<Box<dyn Commands>, TransportError>;
    /// Check the service is still the one this attachment verified.
    fn verify_pinned(&self) -> Result<(), TransportError>;
}

/// The event connection of an attachment, owned by the reader thread. It
/// only subscribes and streams; commands travel on [`Commands`]. Dropping it
/// releases its subscription.
pub trait Events: Send + fmt::Debug {
    /// Watch exactly these Sessions on the next subscribe.
    fn adopt_watched(&mut self, watched: WatchedSessions);
    /// Offer `token` on the next subscribe, under its binding only.
    fn resume_from(&mut self, token: Option<ResumeToken>);
    /// Open the event subscription.
    fn subscribe(&mut self);
    /// Whether the subscription is open.
    fn subscribed(&self) -> bool;
    /// Why the last subscribe was refused, when the service said.
    fn refusal(&mut self) -> Option<TransportError>;
    /// The open subscription's binding, which a resume token must name.
    fn stream_binding(&self) -> Option<StreamBinding>;
    /// Block until a frame, a gap or the end of the stream.
    fn wait_frame(&mut self) -> Result<FramePoll, TransportError>;
    /// A guard for the open stream, or `None` when no stream is open.
    fn cancellation(&self) -> Result<Option<Cancel>, TransportError>;
}

impl Commands for HttpConnection {
    fn peer(&self) -> Result<Box<dyn Commands>, TransportError> {
        Ok(Box::new(self.command_peer()?))
    }

    fn verify_pinned(&self) -> Result<(), TransportError> {
        self.verify_pinned_product()
    }
}

impl Events for HttpConnection {
    fn adopt_watched(&mut self, watched: WatchedSessions) {
        HttpConnection::adopt_watched(self, watched);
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
        HttpConnection::wait_frame(self)
    }

    fn cancellation(&self) -> Result<Option<Cancel>, TransportError> {
        Ok(self
            .stream_cancellation()?
            .map(|cancel| Box::new(cancel) as Cancel))
    }
}

/// The command connection of a window whose service was not ready when it
/// opened. It refuses everything until recovery installs a real attachment.
#[derive(Debug)]
pub struct Detached;

impl Detached {
    fn refusal() -> TransportError {
        TransportError::Unavailable {
            reason: "service starting; draft kept".into(),
        }
    }
}

impl Transport for Detached {
    fn call(&mut self, _request: &WireRequest) -> Result<WireResponse, TransportError> {
        Err(Self::refusal())
    }
}

impl Connection for Detached {
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        Err(Self::refusal())
    }
    fn resubscribe(&mut self) {}
    fn subscribed(&self) -> bool {
        false
    }
}

impl Commands for Detached {
    fn peer(&self) -> Result<Box<dyn Commands>, TransportError> {
        Err(Self::refusal())
    }

    fn verify_pinned(&self) -> Result<(), TransportError> {
        Err(Self::refusal())
    }
}

// A boxed command connection is itself a connection, so a client can own one.
// Every method forwards, so each implementation's own lanes are kept.
impl Transport for Box<dyn Commands> {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        (**self).call(request)
    }
}

impl Connection for Box<dyn Commands> {
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        (**self).poll_frame()
    }
    fn resubscribe(&mut self) {
        (**self).resubscribe();
    }
    fn subscribed(&self) -> bool {
        (**self).subscribed()
    }
    fn retire_stream(&mut self) {
        (**self).retire_stream();
    }
    fn refuse_stream(&mut self, missing: &'static str) {
        (**self).refuse_stream(missing);
    }
    fn watch_session(&mut self, session: Option<grapt_types::SessionId>) -> bool {
        (**self).watch_session(session)
    }
    fn stream_binding(&self) -> Option<StreamBinding> {
        (**self).stream_binding()
    }
    fn resume_from(&mut self, token: Option<ResumeToken>) {
        (**self).resume_from(token);
    }
    fn resume_suffix(&mut self, frames: usize) {
        (**self).resume_suffix(frames);
    }
    fn resume_answered(&mut self, certified: bool) {
        (**self).resume_answered(certified);
    }
    fn begin_reconnect(&mut self) -> Result<Option<bool>, TransportError> {
        (**self).begin_reconnect()
    }
    fn poll_reconnect(&mut self) -> Result<Option<bool>, TransportError> {
        (**self).poll_reconnect()
    }
    fn begin_read(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        (**self).begin_read(request)
    }
    fn poll_read(&mut self) -> Result<Option<WireResponse>, TransportError> {
        (**self).poll_read()
    }
    fn cancel_read(&mut self) {
        (**self).cancel_read();
    }
    fn begin_catalog(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        (**self).begin_catalog(request)
    }
    fn poll_catalog(&mut self) -> Result<Option<WireResponse>, TransportError> {
        (**self).poll_catalog()
    }
    fn catalog_human_wait(&mut self, waiting: bool) {
        (**self).catalog_human_wait(waiting);
    }
    fn cancel_catalog(&mut self) {
        (**self).cancel_catalog();
    }
    fn begin_operator(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        (**self).begin_operator(request)
    }
    fn poll_operator(&mut self) -> Result<Option<WireResponse>, TransportError> {
        (**self).poll_operator()
    }
    fn operator_human_wait(&mut self, waiting: bool) {
        (**self).operator_human_wait(waiting);
    }
    fn cancel_operator(&mut self) {
        (**self).cancel_operator();
    }
    fn begin_tool_read(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        (**self).begin_tool_read(request)
    }
    fn poll_tool_read(&mut self) -> Result<Option<WireResponse>, TransportError> {
        (**self).poll_tool_read()
    }
    fn cancel_tool_read(&mut self) {
        (**self).cancel_tool_read();
    }
}

/// Product health/authentication refusals that `grapt-client` encodes as
/// `TransportError::Io`: these are final credential, DTO, or identity errors,
/// never transient startup conditions.
pub(crate) fn is_terminal_product_refusal(reason: &str) -> bool {
    [
        "product authentication/health returned",
        "product health DTO is invalid",
        "endpoint belongs to a different product",
    ]
    .iter()
    .any(|marker| reason.contains(marker))
}
