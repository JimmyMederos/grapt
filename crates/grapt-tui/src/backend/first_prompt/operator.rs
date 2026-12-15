//! Operator-command and MCP content settlement for staged submissions.
use super::Submissions;
use crate::backend::{commands, delivery::Draft, CommandId, SubmissionSettlement};
use grapt_client::{Client, Connection};

pub(super) struct OperatorCommand {
    pub(super) done: commands::Completion,
    location: Option<grapt_client::wire::FormLocation>,
    catalog: bool,
    pub(super) origin: CommandId,
}

impl Submissions {
    pub(super) fn stage_operator<C: Connection>(
        &mut self,
        client: &Client<C>,
        origin: CommandId,
        done: commands::Completion,
        catalog: bool,
    ) {
        // The request owns its later completion; release the composer now so
        // commands and Session changes stay live.
        self.outcome = Some((
            origin,
            (
                done.text.clone(),
                SubmissionSettlement::Refused(None),
                false,
            ),
        ));
        self.operator = Some(OperatorCommand {
            done,
            location: client.form_location(),
            catalog,
            origin,
        });
    }

    pub(super) fn operator_busy(&self, text: &str) -> bool {
        self.operator.is_some()
            && (text.trim() == "/mcps"
                || grapt_client::composer_commands::argument(text, "/mcp").is_some()
                || grapt_client::composer_commands::argument(text, "/worktree").is_some())
    }

    pub(super) fn advance_operator<C: Connection>(
        &mut self,
        client: &mut Client<C>,
    ) -> Option<String> {
        if self.command.is_some() {
            return None;
        }
        let held = self.operator.take()?;
        // MCP content is settled by the client against the selection it was
        // asked in: a confirmed pin is reported wherever it lands, and
        // content for a Session no longer shown is discarded.
        if client.mcp_content_pending() {
            return self.advance_mcp_content(client, held);
        }
        let origin = held.origin;
        let mut done = held.done;
        if !done.keep_for(client.selected()) || held.location != client.form_location() {
            return Some(self.discard_operator(client, origin, done));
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

    pub(super) fn discard_operator<C: Connection>(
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
        } else if retains_watch(&done.text) {
            // The service may have applied it before the wait was cut off.
            done.notice = "Session changed before the MCP request was confirmed; it may have kept a resource watch. Check /mcp before repeating it; draft kept.".into();
            done.view = Some(commands::View::NoticeText {
                notice: done.notice.clone(),
                rows: vec![done.notice.clone()],
            });
        }
        let notice = done.notice.clone();
        self.command = Some((origin, done));
        notice
    }

    /// Send an MCP content request whose Session the lane made ready. It
    /// waits on the operator connection like one sent when typed. Returns
    /// the notice.
    pub fn operate<C: Connection>(
        &mut self,
        client: &mut Client<C>,
        origin: CommandId,
        mut done: commands::Completion,
    ) -> String {
        if let Some(content) = done.content.take() {
            commands::mcp::send(client, content, &mut done);
        }
        if client.mcp_content_pending() {
            // The request owns its later completion; release the composer.
            self.outcome = Some((
                origin,
                (
                    done.text.clone(),
                    SubmissionSettlement::Refused(None),
                    false,
                ),
            ));
            let notice = done.notice.clone();
            self.operator = Some(OperatorCommand {
                done,
                location: client.form_location(),
                catalog: false,
                origin,
            });
            return notice;
        }
        self.content_settled(client, origin, done)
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
            }
            Err(error) => {
                done.notice = error.to_string();
                done.view = Some(commands::View::Notice(done.notice.clone()));
            }
        }
        Some(self.content_settled(client, origin, done))
    }

    /// Settle MCP content: user content is submitted as a prompt, through
    /// the draft's usual Session and send steps.
    fn content_settled<C: Connection>(
        &mut self,
        client: &Client<C>,
        origin: CommandId,
        mut done: commands::Completion,
    ) -> String {
        if done.prepared_prompt.is_some() && self.drafting.is_some() {
            done.prepared_prompt = None;
            done.consume = false;
            done.notice = "MCP content is still being submitted; new content discarded".into();
            done.view = Some(commands::View::Notice(done.notice.clone()));
        }
        if let Some(prompt) = done.prepared_prompt.take() {
            self.staged_content = true;
            self.drafting = Some(Draft::new(
                client,
                prompt,
                Some(done),
                false,
                Vec::new(),
                (false, origin),
            ));
            return "Preparing MCP content for submission".into();
        }
        let notice = done.notice.clone();
        self.command = Some((origin, done));
        notice
    }
}

/// Whether `text` is an MCP resource read or pin, which may keep a watch on
/// the resource.
fn retains_watch(text: &str) -> bool {
    grapt_client::composer_commands::argument(text, "/mcp").is_some_and(|args| {
        matches!(
            args.split_whitespace().next(),
            Some("read" | "pin" | "unpin")
        )
    })
}
