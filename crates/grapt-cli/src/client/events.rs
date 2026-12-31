//! Advisory subscription and explicit Session-scoped approval attachment.
use super::{AdvisoryStream, ApiClient, ApiClientError};
use grapt_client::api::route;
use grapt_client::contract::Operation;
use grapt_client::transport::{SseFramer, WireRequest};
use grapt_types::SessionId;
use std::collections::VecDeque;

impl ApiClient {
    pub async fn events(&self) -> Result<AdvisoryStream, ApiClientError> {
        self.events_with_approver(None).await
    }

    pub async fn events_with_approver(
        &self,
        session: Option<&SessionId>,
    ) -> Result<AdvisoryStream, ApiClientError> {
        self.subscribe(&route::to(Operation::EventSubscribe, None)?, session, &[])
            .await
    }

    pub(crate) async fn events_with_auto_reply(
        &self,
        session: Option<&SessionId>,
    ) -> Result<AdvisoryStream, ApiClientError> {
        self.subscribe(
            &route::to(Operation::EventSubscribe, None)?,
            session,
            &[("x-grapt-approver-mode", "automatic".into())],
        )
        .await
    }

    /// Subscribe as `session`'s approver for `input` on a stream that also
    /// holds a window on `session`, so a queued prompt never keeps an earlier
    /// prompt's orphaned approval alive while ignoring its events. The turns
    /// the service woke `session` for are its reader's to approve as well. No
    /// question is followed after its turn, so each must be settled by then.
    pub(crate) async fn prompt_events(
        &self,
        session: &SessionId,
        input: &str,
    ) -> Result<AdvisoryStream, ApiClientError> {
        let request =
            route::to(Operation::EventSubscribe, None)?.with_query("session", session.as_str());
        self.subscribe(
            &request,
            Some(session),
            &[
                ("x-grapt-approver-input", input.to_owned()),
                ("x-grapt-approver-woken", session.as_str().to_owned()),
                ("x-grapt-approver-questions", "wait".to_owned()),
            ],
        )
        .await
    }

    /// Hold a window on `session` for as long as the returned stream lives:
    /// once its last window is gone, the service stops what still runs there.
    /// It approves for the turns the service woke `session` for, and never
    /// for a prompt's, whoever sent it.
    pub async fn session_window(
        &self,
        session: &SessionId,
    ) -> Result<AdvisoryStream, ApiClientError> {
        let request =
            route::to(Operation::EventSubscribe, None)?.with_query("session", session.as_str());
        self.subscribe(
            &request,
            None,
            &[
                ("x-grapt-approver-woken", session.as_str().to_owned()),
                ("x-grapt-approver-questions", "wait".to_owned()),
            ],
        )
        .await
    }

    /// Open `request`'s event stream and decode it as advisories under this
    /// command's limits.
    async fn subscribe(
        &self,
        request: &WireRequest,
        approver: Option<&SessionId>,
        approver_headers: &[(&'static str, String)],
    ) -> Result<AdvisoryStream, ApiClientError> {
        let body = self
            .api
            .subscribe(request, approver, approver_headers)
            .await?;
        Ok(AdvisoryStream {
            body,
            framer: SseFramer::new(self.limits.values().sse_frame_bytes),
            pending: VecDeque::new(),
            limits: self.limits,
            skipped_kinds: 0,
            consecutive_skips: 0,
        })
    }
}

#[cfg(test)]
mod tests;
