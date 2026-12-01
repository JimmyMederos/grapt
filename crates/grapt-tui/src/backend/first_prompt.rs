//! Keep submitted drafts and command completions through bounded protocol work.
//! Startup intent.
// Copyright 2025 OpenAI. Modified for the existing Session and command owners.
use super::{
    commands,
    delivery::{Delivered, Delivery, Draft, Drafted, Retry},
    Command, CommandId,
};
use crate::images::Settlement;
use grapt_client::{wire::SessionWireId, Client, ClientError, Connection};

type Navigation = (grapt_client::client::HistoryMove, bool);
pub(super) struct Dispatch {
    pub notice: String,
    pub navigation: Option<Navigation>,
    pub models: Option<Vec<grapt_client::wire::ModelRow>>,
    /// A command whose read or Session change the command lane runs before
    /// it settles.
    pub planned: Option<commands::Completion>,
}

struct OperatorCommand {
    done: commands::Completion,
    location: Option<grapt_client::wire::FormLocation>,
    catalog: bool,
    origin: CommandId,
}

#[derive(Default)]
pub(super) struct Submissions {
    /// A prompt waiting for the lane to create its draft's Session.
    drafting: Option<Draft>,
    /// A prompt held until its launch permissions are confirmed.
    prepared: Option<Delivery>,
    /// A prompt ready to send, waiting for the command lane.
    ready: Option<Delivery>,
    /// Each result names the command that started the work it settles.
    pub outcome: Option<(CommandId, (String, bool, bool))>,
    pub command: Option<(CommandId, commands::Completion)>,
    operator: Option<OperatorCommand>,
    pub image_result: Option<(CommandId, Settlement)>,
    retry_image: Option<(SessionWireId, CommandId)>,
}

impl Submissions {
    pub fn preparing(&self) -> bool {
        self.drafting.is_some() || self.prepared.is_some() || self.ready.is_some()
    }

    /// The prompt whose draft Session the lane creates next, if any.
    pub fn take_drafting(&mut self) -> Option<Draft> {
        self.drafting.take()
    }

    /// The prompt to send now, if any. One for a Session no longer selected
    /// is settled unsent, with the notice that says so.
    pub fn take_ready<C: Connection>(
        &mut self,
        client: &Client<C>,
    ) -> Option<Result<Delivery, String>> {
        let ready = self.ready.take()?;
        if client.selected() == Some(&ready.session) {
            return Some(Ok(ready));
        }
        self.refuse_held(ready);
        Some(Err("Session changed; first prompt kept unsent".into()))
    }

    pub fn submit<C: Connection>(
        &mut self,
        client: &mut Client<C>,
        text: String,
        startup: bool,
        origin: CommandId,
    ) -> Dispatch {
        self.submit_with_files(client, text, startup, Vec::new(), false, origin)
    }

    pub fn submit_image<C: Connection>(
        &mut self,
        client: &mut Client<C>,
        prompt: crate::images::Prompt,
        origin: CommandId,
    ) -> Dispatch {
        self.submit_with_files(client, prompt.text, false, prompt.files, true, origin)
    }

    fn submit_with_files<C: Connection>(
        &mut self,
        client: &mut Client<C>,
        text: String,
        startup: bool,
        files: Vec<grapt_api::u3a::PromptInputFileAttachmentDto>,
        image: bool,
        origin: CommandId,
    ) -> Dispatch {
        let mut dispatched = Dispatch {
            notice: "Preparing launch permissions; draft kept".into(),
            navigation: None,
            models: None,
            planned: None,
        };
        if self.preparing() {
            return dispatched;
        }
        if self.operator.is_some()
            && (text.trim() == "/mcps"
                || grapt_client::composer_commands::argument(&text, "/mcp").is_some()
                || grapt_client::composer_commands::argument(&text, "/worktree").is_some())
        {
            dispatched.notice = "An operator command is still completing; draft kept.".into();
            self.refuse(origin, (text, !startup), image);
            return dispatched;
        }
        if startup || commands::submits_prompt(&text) {
            // The latest page is already held: this move reads nothing.
            let movement = grapt_client::client::HistoryMove::Latest;
            dispatched.navigation = Some((
                movement,
                matches!(client.browse_history(movement), Ok(true)),
            ));
        }
        if !startup {
            let operator_pending = client.operator_request_pending();
            let done = if image {
                commands::prepare(client, &text)
            } else {
                commands::execute(client, &text)
            };
            if let Some(mut done) = done {
                if done.read.is_some() || done.change.is_some() {
                    self.image_result = rejected(image, origin);
                    dispatched.notice = planned_notice(&done).into();
                    dispatched.planned = Some(done);
                    return dispatched;
                }
                if let Some(prompt) = done.prepared_prompt.take() {
                    if image && self.images_blocked(client) {
                        done.notice = image_conflict();
                        dispatched.notice = done.notice.clone();
                        self.image_result = rejected(image, origin);
                        self.command = Some((origin, done));
                    } else {
                        dispatched.notice = SUBMITTING.into();
                        self.drafting = Some(Draft {
                            session: client.selected().cloned(),
                            prompt,
                            command: Some(done),
                            startup: false,
                            files,
                            image,
                            origin,
                        });
                    }
                } else {
                    self.image_result = rejected(image, origin);
                    if matches!(done.view, Some(commands::View::Models)) {
                        dispatched.models = Some(client.models().to_vec());
                    }
                    dispatched.notice = done.notice.clone();
                    if !operator_pending
                        && (client.operator_request_pending() || client.mcp_catalog_pending())
                    {
                        // The request owns its later completion; release the
                        // composer now so commands and Session changes stay live.
                        self.outcome = Some((origin, (done.text.clone(), false, false)));
                        self.operator = Some(OperatorCommand {
                            done,
                            location: client.form_location(),
                            catalog: client.mcp_catalog_pending(),
                            origin,
                        });
                    } else {
                        self.command = Some((origin, done));
                    }
                }
                return dispatched;
            }
        }
        if image && self.images_blocked(client) {
            self.refuse(origin, (text, true), image);
            dispatched.notice = image_conflict();
            return dispatched;
        }
        dispatched.notice = SUBMITTING.into();
        self.drafting = Some(Draft {
            session: client.selected().cloned(),
            prompt: text,
            command: None,
            startup,
            files,
            image,
            origin,
        });
        dispatched
    }

    /// Settle a draft's Session creation the lane finished: the prompt
    /// waits for its launch permissions, or is ready to send; a refusal
    /// keeps the draft. Returns the notice.
    pub fn drafted<C: Connection>(
        &mut self,
        client: &Client<C>,
        Drafted { draft, result }: Drafted,
    ) -> String {
        match result {
            Err(notice) => {
                self.refuse_with(draft, notice.clone());
                notice
            }
            Ok(()) if matches!(client.launch_preset_ready(), Ok(false)) => {
                self.hold(client, draft);
                "Preparing launch permissions; draft kept".into()
            }
            Ok(()) => self.finish(client, draft),
        }
    }

    /// A prompt that will not be sent, and its image, settled for the
    /// command that sent it.
    fn refuse(&mut self, origin: CommandId, (text, human): (String, bool), image: bool) {
        self.outcome = Some((origin, (text, false, human)));
        self.image_result = rejected(image, origin);
    }

    fn images_blocked<C: Connection>(&self, client: &Client<C>) -> bool {
        // One uncertain image snapshot follows the global draft. Other Sessions
        // may navigate/read, but cannot replace it with a second image send.
        self.retry_image.is_some() || client.has_unconfirmed_prompt()
    }

    fn hold<C: Connection>(&mut self, client: &Client<C>, draft: Draft) {
        if let Some(session) = client.selected() {
            self.prepared = Some(draft.bound(session.clone()));
        } else {
            self.refuse_with(draft, ClientError::NoSelection.to_string());
        }
    }

    /// The HTTP completion wakes the existing driver; no polling timer or retry.
    pub fn advance<C: Connection>(&mut self, client: &mut Client<C>) -> Option<String> {
        if let Some(notice) = self.advance_operator(client) {
            return Some(notice);
        }
        let held = self.prepared.as_ref()?;
        if client.selected() == Some(&held.session)
            && matches!(client.launch_preset_ready(), Ok(false))
        {
            return None;
        }
        let held = self.prepared.take()?;
        if client.selected() != Some(&held.session) {
            self.refuse_held(held);
            return Some("Session changed; first prompt kept unsent".into());
        }
        self.ready = Some(held);
        Some(SUBMITTING.into())
    }

    fn advance_operator<C: Connection>(&mut self, client: &mut Client<C>) -> Option<String> {
        if self.command.is_some() {
            return None;
        }
        let held = self.operator.take()?;
        let origin = held.origin;
        let mut done = held.done;
        if !done.keep_for(client.selected()) || held.location != client.form_location() {
            return Some(self.discard_operator(client, origin, done));
        }
        if client.mcp_content_pending() {
            return self.advance_mcp_content(client, OperatorCommand { done, ..held });
        }
        let side = client.side_question_pending();
        let worktree = client.worktree_pending();
        let result = if client.claude_plugin_pending() {
            client.poll_claude_plugin()
        } else if worktree {
            client.poll_worktree()
        } else if side {
            client.poll_side_question().map(|answer| {
                answer.map(|answer| {
                    let question = grapt_client::composer_commands::argument(&done.text, "/side")
                        .unwrap_or_default()
                        .trim();
                    commands::side_answer(question, answer)
                })
            })
        } else if held.catalog {
            if client.mcp_catalog_pending() {
                Ok(None)
            } else if let Some(error) = client.mcp_refusal() {
                Err(grapt_client::ClientError::Mcp(error.into()))
            } else {
                let verbose = grapt_client::composer_commands::argument(&done.text, "/mcp")
                    .is_some_and(|args| args.eq_ignore_ascii_case("verbose"));
                Ok(Some(if verbose {
                    grapt_client::view::mcp_detail_lines(client, 120)
                } else {
                    grapt_client::view::mcp_summary_lines(client, 120)
                }))
            }
        } else if client.mcp_auth_pending() {
            client.poll_mcp_auth()
        } else if grapt_client::composer_commands::argument(&done.text, "/worktree").is_some() {
            Err(grapt_client::ClientError::Worktree(format!(
                "Worktree request canceled; draft kept. {}",
                client.worktree_uncertainty()
            )))
        } else {
            Err(grapt_client::ClientError::Mcp(
                "Operator request canceled after Session or project change.".into(),
            ))
        };
        // /worktree open may select its NEW session before a later attachment
        // read fails. Preserve that uncertainty notice under the resulting
        // selection, after the captured source/session fence already passed.
        if worktree {
            done.session = client.selected().cloned();
        }
        match result {
            Ok(None) => {
                self.operator = Some(OperatorCommand { done, ..held });
                return None;
            }
            Ok(Some(lines)) => {
                done.consume = true;
                done.view = Some(if held.catalog {
                    commands::View::Mcp {
                        rows: lines,
                        verbose: grapt_client::composer_commands::argument(&done.text, "/mcp")
                            .is_some_and(|args| args.eq_ignore_ascii_case("verbose")),
                    }
                } else {
                    commands::View::Text(lines)
                });
                done.notice = if side {
                    "Side answer opened; close the pane to return to the conversation."
                } else {
                    "Connected"
                }
                .into();
            }
            Err(error) => {
                done.notice = error.to_string();
                if grapt_client::composer_commands::argument(&done.text, "/worktree").is_some() {
                    done.worktree_failure(client.worktree_request_details());
                } else {
                    done.view = Some(commands::View::Notice(done.notice.clone()));
                }
            }
        }
        let notice = done.notice.clone();
        self.command = Some((origin, done));
        Some(notice)
    }

    fn discard_operator<C: Connection>(
        &mut self,
        client: &mut Client<C>,
        origin: CommandId,
        mut done: commands::Completion,
    ) -> String {
        let worktree = grapt_client::composer_commands::argument(&done.text, "/worktree").is_some();
        client.cancel_operator_request();
        client.cancel_mcp_catalog();
        done.consume = false;
        done.view = None;
        done.notice = if worktree {
            format!(
                "Session or location changed; draft kept. {}",
                client.worktree_uncertainty()
            )
        } else {
            "Session or location changed; operator result discarded; draft kept.".into()
        };
        if worktree {
            // Keep the safety notice through publication's second fence;
            // the old command still cannot consume or replace the draft.
            done.session = client.selected().cloned();
            done.replacement = None;
            done.worktree_failure(client.worktree_request_details());
        }
        let notice = done.notice.clone();
        self.command = Some((origin, done));
        notice
    }

    fn advance_mcp_content<C: Connection>(
        &mut self,
        client: &mut Client<C>,
        held: OperatorCommand,
    ) -> Option<String> {
        let origin = held.origin;
        let mut done = held.done;
        match client.poll_mcp_content() {
            Ok(None) => {
                self.operator = Some(OperatorCommand { done, ..held });
                return None;
            }
            Ok(Some(content)) => {
                done.view = None;
                commands::mcp::complete(client, content, &mut done);
                if let Some(prompt) = done.prepared_prompt.take() {
                    self.drafting = Some(Draft {
                        session: client.selected().cloned(),
                        prompt,
                        command: Some(done),
                        startup: false,
                        files: Vec::new(),
                        image: false,
                        origin,
                    });
                    return Some("Preparing MCP content for submission".into());
                }
            }
            Err(error) => {
                done.notice = error.to_string();
                done.view = Some(commands::View::Notice(done.notice.clone()));
            }
        }
        let notice = done.notice.clone();
        self.command = Some((origin, done));
        Some(notice)
    }

    pub fn retry_result(&mut self, session: Option<&SessionWireId>, accepted: bool) {
        if accepted
            && self
                .retry_image
                .as_ref()
                .is_some_and(|(held, _)| Some(held) == session)
        {
            self.image_result = self
                .retry_image
                .take()
                .map(|(_, origin)| (origin, Settlement::Accepted));
        }
    }

    pub fn cancel_for(&mut self, command: &Command) {
        if matches!(
            command,
            Command::Select(_)
                | Command::Interrupt(_)
                | Command::InterruptAndResume(_)
                | Command::Quit(_)
        ) {
            self.cancel_held();
        }
    }

    /// Settle any held or ready prompt unsent.
    pub fn cancel_held(&mut self) {
        if let Some(draft) = self.drafting.take() {
            self.refuse_draft(draft);
        }
        if let Some(held) = self.prepared.take().or_else(|| self.ready.take()) {
            self.refuse_held(held);
        }
    }

    /// A prompt that cannot be sent, settled unsent with `notice`: a
    /// composer command keeps its own result, so its task stays editable.
    fn refuse_with(&mut self, draft: Draft, notice: String) {
        let Some(mut done) = draft.command else {
            return self.refuse_draft(draft);
        };
        self.image_result = rejected(draft.image, draft.origin);
        if done.view.is_none() {
            done.view = Some(commands::View::Notice(notice.clone()));
        }
        done.notice = notice;
        self.command = Some((draft.origin, done));
    }

    /// A prompt whose draft Session will not be created, settled unsent for
    /// the command that started it.
    fn refuse_draft(&mut self, draft: Draft) {
        self.image_result = rejected(draft.image, draft.origin);
        let text = draft.command.map_or(draft.prompt, |done| done.text);
        self.outcome = Some((draft.origin, (text, false, !draft.startup)));
    }

    /// A held or ready prompt that will not be sent, settled for the
    /// command that started it.
    fn refuse_held(&mut self, held: Delivery) {
        self.image_result = rejected(held.image, held.origin);
        self.outcome = Some(held.refused());
    }

    /// Ready a prompt for the command lane, which sends it.
    fn finish<C: Connection>(&mut self, client: &Client<C>, draft: Draft) -> String {
        let Some(session) = client.selected().cloned() else {
            let notice = ClientError::NoSelection.to_string();
            self.refuse_with(draft, notice.clone());
            return notice;
        };
        self.ready = Some(draft.bound(session));
        SUBMITTING.into()
    }

    /// Settle a delivery the lane finished: its draft, its composer command
    /// and its images, as the answer leaves them.
    /// Everything is judged against the Session the prompt was bound to,
    /// whatever is selected now. Also returns that Session if the prompt may
    /// have started work there.
    pub fn delivered<C: Connection>(
        &mut self,
        client: &Client<C>,
        Delivered { delivery, result }: Delivered,
    ) -> (String, Option<SessionWireId>) {
        let Delivery {
            session,
            prompt,
            command,
            startup,
            image,
            origin,
            ..
        } = delivery;
        let started = started_on(client, &session, &result);
        self.image_result = image.then(|| {
            let settlement = if result.is_ok() {
                Settlement::Accepted
            } else if client.holds_unconfirmed(&session) {
                self.retry_image = Some((session.clone(), origin));
                Settlement::Unconfirmed
            } else {
                Settlement::Rejected
            };
            (origin, settlement)
        });
        let notice = result
            .as_ref()
            .map_or_else(ToString::to_string, |()| "Connected".into());
        if let Some(mut done) = command {
            done.session = Some(session);
            done.consume = result.is_ok();
            done.sent = result.is_ok();
            if done.consume {
                done.replacement = None;
            }
            done.notice = notice.clone();
            if result.is_err() {
                done.view = Some(commands::View::Notice(notice.clone()));
            }
            self.command = Some((origin, done));
        } else {
            self.outcome = Some((origin, (prompt, result.is_ok(), !startup)));
        }
        (notice, started)
    }

    /// Create a waiting draft's Session and send a ready prompt as the
    /// command lane would, on the client's own connection, and settle them:
    /// how a test runs a delivery without the lane.
    #[cfg(test)]
    pub fn send_ready<C: Connection>(&mut self, client: &mut Client<C>) -> Option<String> {
        let mut notice = None;
        if let Some(draft) = self.drafting.take() {
            let first = draft.begin(client);
            let drafted = super::step::run(client, first, |draft, _, done| {
                super::step::Turn::Settle(draft.settle(done))
            });
            notice = Some(self.drafted(client, drafted));
        }
        let ready = match self.take_ready(client) {
            None => return notice,
            Some(Ok(ready)) => ready,
            Some(Err(notice)) => return Some(notice),
        };
        let first = super::delivery::begin(client, ready);
        let delivered = super::step::run(client, first, |flow, client, done| {
            flow.advance(client, done)
        });
        Some(self.delivered(client, delivered).0)
    }

    /// Settle a composer command's read, change or staged prompt as the
    /// command lane would: how a test runs a command to its end without the lane. A
    /// prompt held for its launch permissions leaves the command unsent.
    #[cfg(test)]
    pub fn send_staged<C: Connection>(
        client: &mut Client<C>,
        mut done: commands::Completion,
    ) -> Option<commands::Completion> {
        if done.read.is_some() {
            let first = commands::inspection::begin(client, done);
            return Some(super::step::run(
                client,
                first,
                |inspection, client, result| inspection.advance(client, result),
            ));
        }
        if done.change.is_some() {
            let first = commands::session::begin(client, done);
            return Some(super::step::run(client, first, |change, client, result| {
                change.advance(client, result)
            }));
        }
        let Some(prompt) = done.prepared_prompt.take() else {
            return Some(done);
        };
        let mut submissions = Self {
            drafting: Some(Draft {
                session: client.selected().cloned(),
                prompt,
                command: Some(done),
                startup: false,
                files: Vec::new(),
                image: false,
                origin: CommandId::TEST,
            }),
            ..Self::default()
        };
        submissions.send_ready(client);
        let held = submissions.prepared.take().and_then(|held| held.command);
        submissions.command.take().map(|(_, done)| done).or(held)
    }

    /// Settle a retry the lane finished. A retry that may not clear the
    /// composer reports that an earlier submission was sent instead. Also
    /// returns the retried Session if the retry may have started work there.
    pub fn retried<C: Connection>(
        &mut self,
        client: &Client<C>,
        retry: Retry,
    ) -> (Result<(), ClientError>, Option<SessionWireId>) {
        let Retry {
            origin,
            session,
            text,
            result,
        } = retry;
        let started = session
            .as_ref()
            .and_then(|session| started_on(client, session, &result));
        self.retry_result(session.as_ref(), result.is_ok());
        let result = match result {
            Ok(clear) => {
                self.outcome = Some((origin, (text, clear, clear)));
                if clear {
                    Ok(())
                } else {
                    Err(ClientError::EarlierSubmitted)
                }
            }
            Err(error) => {
                self.outcome = Some((origin, (text, false, true)));
                Err(error)
            }
        };
        (result, started)
    }
}

/// `session` if a prompt for it may have started work there: it was
/// accepted, an earlier one was confirmed, or one is still unconfirmed.
pub(super) fn started_on<C: Connection, T>(
    client: &Client<C>,
    session: &SessionWireId,
    result: &Result<T, ClientError>,
) -> Option<SessionWireId> {
    let landed = result.is_ok()
        || matches!(result, Err(ClientError::EarlierSubmitted))
        || client.holds_unconfirmed(session);
    landed.then(|| session.clone())
}

const SUBMITTING: &str = "Submitting; draft kept until confirmed";

pub(super) fn ready<C: Connection>(client: &Client<C>, startup: crate::launch::Readiness) -> bool {
    startup.can_submit()
        && client.ready_to_chat()
        && matches!(client.launch_preset_ready(), Ok(true))
        && !crate::launch::protected(client)
}

pub(super) fn notice<C: Connection>(client: &Client<C>, status: &str) -> String {
    if let Some(reason) = client.service_stop_notice() {
        return reason.to_owned();
    }
    let status = if status != "Connected" || client.ready_to_chat() {
        status.to_owned()
    } else if client.catalog_pending() {
        "Loading models…".into()
    } else if client.models().is_empty() {
        format!(
            "No model available: {}",
            client
                .catalog_status()
                .unwrap_or("choose a configured provider")
        )
    } else {
        "Choose an agent and model".into()
    };
    // A live-event gap recovers by itself and is shown as its own neutral,
    // self-clearing line. Routing it through `status` turned it into a pinned
    // warning block with filler, which outlived the condition it described.
    status
}

#[cfg(test)]
mod tests;

fn image_conflict() -> String {
    "Resolve the earlier submission with Alt+R in its Session before sending more images; draft kept".into()
}

/// What the composer shows while the lane runs a planned command.
fn planned_notice(done: &commands::Completion) -> &'static str {
    if done.read.is_some() {
        "Reading from the service; draft kept"
    } else {
        "Waiting for the service; draft kept"
    }
}

/// An image prompt that will not be sent, settled for the command that sent it.
fn rejected(image: bool, origin: CommandId) -> Option<(CommandId, Settlement)> {
    image.then_some((origin, Settlement::Rejected))
}
