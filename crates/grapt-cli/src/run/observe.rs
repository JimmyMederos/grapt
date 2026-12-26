//! Terminal waiting, durable message/permission emission, and automatic replies.

use std::io::Write;

use grapt_api::wire::SessionMessageInfoDto;
use grapt_api::SessionMessagesResponseDto;
use grapt_types::SessionId;

use super::permission_stall;
use super::{
    auto_refusal, auto_reply_for, progress, refused_request, PermissionWatch, RunError,
    RunRendering, RunRows, RunWatch, Runner, MAX_ADMISSION_PAGES, TERMINAL_POLL_INTERVAL,
};
use crate::render::{admission, not_run_yet_for};
use crate::{ApiClientError, BoundedOutput, CursorPage, OutputMode};

pub(super) type PageDigest = [u8; 32];

/// Hash the same compact JSON that machine output uses, including pagination,
/// metadata and row order. No page-sized scratch buffer on quiet polls.
pub(super) fn page_digest(page: &impl serde::Serialize) -> Result<PageDigest, ApiClientError> {
    use sha2::{Digest, Sha256};

    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, page).map_err(|_| ApiClientError::Encode)?;
    Ok(hash.finalize().into())
}

impl PermissionWatch {
    /// Commit only after output and any automatic replies succeeded. Keep
    /// the decoded page only if a timeout could need its live requests.
    pub(super) fn record(
        &mut self,
        digest: PageDigest,
        page: grapt_api::PermissionListResponseDto,
    ) {
        let pending = page.data().get().as_slice().iter().any(|request| {
            matches!(
                request,
                grapt_api::wire::PermissionRequestStateDto::Pending(_)
            )
        });
        self.pending = pending.then_some(page);
        self.last = Some(digest);
    }
}

impl Runner {
    pub(super) async fn wait_for_terminal<O: Write, E: Write>(
        &self,
        session: &SessionId,
        admitted: &str,
        events: &mut crate::client::AdvisoryStream,
        watch: &mut RunWatch,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<(), RunError> {
        // Retain one timer so a steady stream cannot defer activity polling.
        let poll = tokio::time::sleep(TERMINAL_POLL_INTERVAL);
        tokio::pin!(poll);
        loop {
            tokio::select! {
                event = events.next() => match event {
                    Ok(event) => {
                        watch.count_event()?;
                        if event.session_id().is_none_or(|candidate| candidate == session) {
                            if let Some(record) = event.cursor_record()? {
                                let page = CursorPage::try_new(vec![record], None, self.client.limits())?;
                                watch.convergence.admit_advisory(page)?;
                            }
                            if event.is_live_progress() {
                                watch.waiting.observe(true);
                            } else if event.requires_durable_relist() {
                                self.observe_progress(session, admitted, watch, output).await?;
                            }
                            if event.is_terminal() && !self.client.session_active(session).await? {
                                return Ok(());
                            }
                        }
                    }
                    Err(_advisory_error) => {
                        // Recheck durable truth before rebinding the advisory stream.
                        self.observe_progress(session, admitted, watch, output).await?;
                        let Some(activity) = self.client.session_activity(session).await? else {
                            if self.resident {
                                *events = self.client.events_with_auto_reply(
                                    (self.auto != crate::AutoReply::Off).then_some(session),
                                ).await?;
                            }
                            return Ok(());
                        };
                        observe_command(&activity, watch);
                        watch.waiting.reconnect()?;
                        *events = self.client.events_with_auto_reply(
                            (self.auto != crate::AutoReply::Off).then_some(session),
                        ).await?;
                    }
                },
                () = &mut poll => {
                    watch.waiting.observe(
                        self.emit_changed_permissions(session, &mut watch.permissions, output).await?,
                    );
                    let Some(activity) = self.client.session_activity(session).await? else {
                        return Ok(());
                    };
                    self.require_live_service().await?;
                    observe_command(&activity, watch);
                    if watch.waiting.quiet_poll_exhausted() {
                        return Err(RunError::TerminalTimeout {
                            maximum: watch.waiting.max_quiet_polls,
                            pending: permission_stall::pending_permission_stall(&watch.permissions.pending, session),
                        });
                    }
                    poll.as_mut().reset(tokio::time::Instant::now() + TERMINAL_POLL_INTERVAL);
                }
            }
        }
    }

    /// A host can still answer reads once nothing runs its turns, so a Session
    /// that is still active is no proof that it will ever settle.
    pub(super) async fn require_live_service(&self) -> Result<(), RunError> {
        match self.client.service_ended().await {
            Some(end) => Err(ApiClientError::EmbeddedServiceExited { end }.into()),
            None => Ok(()),
        }
    }

    async fn observe_progress<O: Write, E: Write>(
        &self,
        session: &SessionId,
        admitted: &str,
        watch: &mut RunWatch,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<(), RunError> {
        let (changed, _) = self
            .emit_changed_messages(
                session,
                admitted,
                &mut watch.last_messages,
                &mut watch.rendering,
                output,
                false,
            )
            .await?;
        let permissions_changed = self
            .emit_changed_permissions(session, &mut watch.permissions, output)
            .await?;
        if changed || permissions_changed {
            watch.note_durable_progress();
        }
        watch.waiting.observe(changed);
        watch.waiting.observe(permissions_changed);
        Ok(())
    }

    /// Machine modes emit each changed page; text mode renders the answer.
    /// Returns whether the newest page changed (durable progress) and, in text
    /// mode or at terminal, this run's rows newest-first. At terminal a run
    /// whose admitted prompt its history never shows is refused, not a success.
    pub(super) async fn emit_changed_messages<O: Write, E: Write>(
        &self,
        session: &SessionId,
        admitted: &str,
        last: &mut Option<PageDigest>,
        rendering: &mut RunRendering,
        output: &mut BoundedOutput<O, E>,
        terminal: bool,
    ) -> Result<(bool, Vec<SessionMessageInfoDto>), RunError> {
        let messages = self.client.messages(session).await?;
        let digest = page_digest(&messages)?;
        let changed = last.as_ref() != Some(&digest);
        let text = self.output_schema.is_none() && matches!(output.mode(), OutputMode::Text);
        if changed {
            if matches!(output.mode(), OutputMode::Json) {
                output.machine(&messages)?;
            }
            *last = Some(digest);
        }
        if matches!(output.mode(), OutputMode::Jsonl) {
            rendering
                .jsonl
                .publish(&self.client, session, &messages, terminal, output)
                .await?;
        }
        if !text && !terminal {
            return Ok((changed, Vec::new()));
        }
        let run = match self.since_admission(session, admitted, messages).await? {
            Some(RunRows::Run(run)) => run,
            // A queued prompt is not history yet; its not-run-yet notice is.
            Some(RunRows::Queued(notice)) if terminal => return Err(RunError::NotRunYet(notice)),
            Some(RunRows::Queued(_)) => Vec::new(),
            None if terminal => {
                return Err(RunError::AdmissionUnseen {
                    session: session.clone(),
                    message: admitted.to_owned(),
                });
            }
            // The prompt is not durable yet: nothing of this run is either.
            None => Vec::new(),
        };
        if text {
            rendering.text.render(&run, output, terminal)?;
        }
        Ok((changed, run))
    }

    /// This run's rows, newest-first: every row newer than its admitted prompt.
    /// History is paged newest-first from `newest`, so a turn longer than one
    /// page is read back through the page cursors, bounded. A queued prompt is
    /// not history until it runs, so the walk that does not meet the prompt
    /// first meets that prompt's own not-run-yet notice, at any depth. `None`
    /// when the history ends with neither.
    pub(super) async fn since_admission(
        &self,
        session: &SessionId,
        admitted: &str,
        newest: SessionMessagesResponseDto,
    ) -> Result<Option<RunRows>, RunError> {
        let mut run = Vec::new();
        let mut page = newest;
        for _page in 0..MAX_ADMISSION_PAGES {
            let rows = page.data().get().as_slice();
            if let Some(position) = admission(rows, admitted) {
                run.extend_from_slice(&rows[..position]);
                return Ok(Some(RunRows::Run(run)));
            }
            // A prompt that ran later is newer than its notice, so meeting
            // the notice first means the prompt is still queued.
            if let Some(notice) = not_run_yet_for(rows, admitted) {
                return Ok(Some(RunRows::Queued(notice)));
            }
            run.extend_from_slice(rows);
            let next = page
                .cursor()
                .get()
                .next()
                .as_value()
                .map(|cursor| cursor.as_str().to_owned());
            let Some(cursor) = next.filter(|_| !rows.is_empty()) else {
                return Ok(None);
            };
            page = self.client.messages_at(session, &cursor).await?;
        }
        Err(RunError::AdmissionPageBound {
            maximum: MAX_ADMISSION_PAGES,
        })
    }

    pub(super) async fn emit_changed_permissions<O: Write, E: Write>(
        &self,
        session: &SessionId,
        watch: &mut PermissionWatch,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<bool, RunError> {
        let permissions = self.client.session_permissions(session).await?;
        let digest = page_digest(&permissions)?;
        if watch.last.as_ref() == Some(&digest) {
            return Ok(false);
        }
        if !permissions.data().get().as_slice().is_empty() {
            progress(
                output,
                &permissions,
                &format!("pending permissions for {session}"),
            )?;
            if self.auto != crate::AutoReply::Off {
                let refused = self.auto_reply(session, &permissions, output).await?;
                watch.refused = watch.refused.take().or(refused);
            }
        }
        watch.record(digest, permissions);
        Ok(true)
    }

    /// Automatic replies use the server's semantic classification. Authority
    /// changes and unknown consequences always require an explicit decision;
    /// ordinary removal also requires one under `--auto`.
    ///
    /// A rejection also rejects every other waiting request in the Session, so
    /// approvals go first and keep the decision their own policy gives them.
    /// Returns the first request these replies rejected.
    /// Planned automatic replies for one permission page: approvals first, then
    /// rejections with their operator-facing request label and refusal reason.
    pub(super) fn plan_auto_replies(
        &self,
        permissions: &grapt_api::PermissionListResponseDto,
    ) -> Result<AutoReplyPlan, RunError> {
        let rows = serde_json::to_value(permissions).map_err(|_| ApiClientError::Encode)?;
        let (rejected_rows, approved_rows): (Vec<_>, Vec<_>) =
            pending_rows(&rows).partition(|(_, action, row)| {
                auto_reply_for(action, self.auto, row.get("metadata")) == "reject"
            });
        let mut approved = Vec::with_capacity(approved_rows.len());
        for (id, _, _) in approved_rows {
            approved.push(grapt_client::api::route::permission(id)?);
        }
        let mut rejected = Vec::with_capacity(rejected_rows.len());
        for (id, action, row) in rejected_rows {
            let permission = grapt_client::api::route::permission(id)?;
            let resources: Vec<&str> = row["resources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let request = refused_request(action, &resources);
            let refusal = auto_refusal(&request, action, self.auto, row.get("metadata"));
            rejected.push((permission, request, refusal));
        }
        Ok(AutoReplyPlan { approved, rejected })
    }

    async fn auto_reply<O: Write, E: Write>(
        &self,
        session: &SessionId,
        permissions: &grapt_api::PermissionListResponseDto,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<Option<String>, RunError> {
        let plan = self.plan_auto_replies(permissions)?;
        for permission in plan.approved {
            let reply = self
                .client
                .reply_permission(session, &permission, "once", None)
                .await;
            settled(reply)?;
        }
        let mut first = None;
        for (permission, request, refusal) in plan.rejected {
            let reply = self
                .client
                .reply_permission(session, &permission, "reject", Some(&refusal))
                .await;
            // Reported only once the service took it: another client may have
            // approved the request first.
            if settled(reply)? == Settled::ByThisReply {
                output.diagnostic(&refusal)?;
                first.get_or_insert(request);
            }
        }
        Ok(first)
    }
}

/// A command that is alive may be silent for hours; a server that is up
/// without one is not progressing. Nor is a run waiting for a permission,
/// whatever else it left running.
fn observe_command(activity: &grapt_client::api::SessionActivity, watch: &mut RunWatch) {
    let waits_for_reply = watch.permissions.pending.is_some();
    watch
        .waiting
        .observe(activity.command_running && !waits_for_reply);
}

pub(super) struct AutoReplyPlan {
    pub(super) approved: Vec<grapt_client::wire::PermissionWireId>,
    pub(super) rejected: Vec<(grapt_client::wire::PermissionWireId, String, String)>,
}

#[derive(PartialEq, Eq)]
pub(super) enum Settled {
    ByThisReply,
    Earlier,
}

/// A conflict means the request is no longer waiting: an earlier rejection or
/// another client settled it first. Any other refusal ends the run, because the
/// request may still be open.
pub(super) fn settled(reply: Result<(), ApiClientError>) -> Result<Settled, RunError> {
    match reply {
        Ok(()) => Ok(Settled::ByThisReply),
        Err(error) if error.refused_status() == Some(http::StatusCode::CONFLICT) => {
            Ok(Settled::Earlier)
        }
        Err(error) => Err(RunError::Api(error)),
    }
}

/// The identifier, action and full row of each request awaiting a decision.
fn pending_rows(
    page: &serde_json::Value,
) -> impl Iterator<Item = (&str, &str, &serde_json::Value)> {
    page["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["status"] == "pending")
        .filter_map(|row| Some((row["id"].as_str()?, row["action"].as_str()?, row)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn digest_covers_the_complete_permission_page() -> Result<(), Box<dyn std::error::Error>> {
        let mut page = serde_json::json!({"data": [{
            "id":"per_1","sessionID":"ses_1","action":"fs.modify",
            "resources":["a.txt"],"status":"pending","metadata":{"key":"a"}
        }], "hasMore":false});
        let mut watch = PermissionWatch::default();
        for (path, value) in [
            ("/hasMore", serde_json::json!(false)),
            ("/hasMore", serde_json::json!(true)),
            ("/data/0/metadata/key", serde_json::json!("b")),
            ("/data/0/resources/0", serde_json::json!("b.txt")),
            ("/data", serde_json::json!([])),
        ] {
            *page.pointer_mut(path).ok_or("missing page field")? = value;
            let dto: grapt_api::PermissionListResponseDto = serde_json::from_value(page.clone())?;
            let digest = page_digest(&dto)?;
            assert_eq!(digest[..], Sha256::digest(serde_json::to_vec(&dto)?)[..]);
            assert_ne!(watch.last, Some(digest));
            assert_eq!(page_digest(&dto)?, digest);
            watch.record(digest, dto);
            assert_eq!(watch.pending.is_some(), path != "/data");
        }
        Ok(())
    }
}
