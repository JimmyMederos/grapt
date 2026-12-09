//! Resuming a positions stream (B3 S3b-2): the binding a subscribe is opened
//! under, and the `Last-Event-ID` it carries only when that binding is the one
//! the client's resume token names.
use super::*;
use crate::connection::{ResumeToken, StreamBinding};
use crate::subscription;

impl HttpConnection {
    /// The binding a subscribe opened now would have.
    pub(super) fn binding_for(&self) -> StreamBinding {
        subscription::binding(
            self.address.to_string(),
            self.credential.header_value(),
            self.watched_session(),
        )
    }

    /// The id a subscribe resumes from: the offered token's, when the
    /// subscribe's binding is exactly the token's.
    pub(super) fn resume_header(&self) -> Option<&str> {
        subscription::resume_id(self.resume.as_ref(), &self.binding_for())
    }

    /// Keep a token only when its id is a safe header value.
    pub(super) fn offer_resume(&mut self, token: Option<ResumeToken>) {
        self.resume = subscription::accepted(token);
    }

    /// The open stream's binding, recorded when it was installed.
    pub(super) fn open_binding(&self) -> Option<StreamBinding> {
        self.stream.as_ref().and(self.stream_binding.clone())
    }
}
