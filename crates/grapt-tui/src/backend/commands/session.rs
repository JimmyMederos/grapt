//! Slash commands that change a Session or recover its durable effects:
//! `/new`, `/rename`, `/compact`, `/reconcile`, `/fork`, `/rewind`,
//! `/resume` and `/undo`. Each is planned when it is typed and run on the
//! command lane a step at a time, so the protocol loop keeps publishing; its
//! completion settles when the last step is answered.
//! Apache-2.0, Copyright 2025 OpenAI (licenses/openai-codex/).
use super::{Completion, Effect, View};
use crate::backend::step::Turn;
use grapt_client::{
    composer_commands::argument, wire::SessionWireId, Accepted, Client, ClientError, Connection,
    Done, SelectionStamp,
};

/// What a planned Session change does.
#[derive(Debug)]
pub enum Change {
    Create,
    Rename(String),
    Compact(Option<String>),
    Reconcile,
    /// Fork the latest history, or before the nth most recent prompt.
    Fork(Option<u64>),
    /// Rewind before the nth most recent prompt; a chooser's rewind also
    /// names the prompt it showed there.
    Rewind(u64, Option<grapt_client::client::ShownPrompt>),
    Resume(Target),
    Undo,
    UndoApply,
    Redo,
    RedoApply,
}

/// The Session `/resume` names.
#[derive(Debug)]
pub enum Target {
    Id(SessionWireId),
    /// A saved title; empty opens the Session picker.
    Title(String),
}

/// A Session change on the lane, and the completion it settles.
#[derive(Debug)]
pub(in crate::backend) struct Changing {
    stage: Stage,
    done: Completion,
    /// The selection the change began in, taken before its first request:
    /// every later step is bound to it.
    stamp: SelectionStamp,
}

/// Where a change stands: the step whose answer comes next.
#[derive(Debug)]
enum Stage {
    Create,
    Rename,
    /// The Session list re-read after a rename.
    Renamed,
    Compact,
    Reconcile,
    Fork,
    /// The confirmed child is being entered with the current choices.
    ForkOpen {
        session: SessionWireId,
        prompt: Option<String>,
    },
    Rewind,
    /// The Session list read to find a title.
    Find(String),
    Resume,
    Undo,
    Redo,
}

pub(super) fn create(text: &str, done: &mut Completion) {
    if matches!(text.trim(), "/new" | "/clear") {
        done.change = Some(Change::Create);
    } else {
        let name = if argument(text, "/clear").is_some() {
            "/clear"
        } else {
            "/new"
        };
        done.notice =
            format!("Use {name} to start a session with the selected agent, model and effort.");
    }
}

pub(super) fn compact(text: &str, done: &mut Completion) {
    let instructions = argument(text, "/compact").unwrap_or_default().trim();
    done.change = Some(Change::Compact(
        (!instructions.is_empty()).then(|| instructions.to_owned()),
    ));
}

pub(super) fn rename(text: &str, done: &mut Completion) {
    let title = argument(text, "/rename").unwrap_or_default().trim();
    if title.is_empty() {
        done.notice = "Use /rename <session title>.".into();
    } else {
        done.change = Some(Change::Rename(title.to_owned()));
    }
}

pub(super) fn fork(text: &str, done: &mut Completion) {
    let args = argument(text, "/fork").unwrap_or_default().trim();
    let prompts = if args.is_empty() {
        Some(None)
    } else {
        args.parse::<u64>()
            .ok()
            .filter(|n| (1..=200).contains(n))
            .map(Some)
    };
    match prompts {
        Some(prompts) => done.change = Some(Change::Fork(prompts)),
        None => done.notice = "Use /fork or /fork <1–200 earlier prompts>.".into(),
    }
}

pub(super) fn rewind(text: &str, done: &mut Completion) {
    let value = argument(text, "/rewind").unwrap_or_default().trim();
    let prompts = if value.is_empty() {
        Some(1)
    } else {
        value.parse::<u64>().ok()
    };
    match prompts.filter(|count| (1..=200).contains(count)) {
        Some(prompts) => done.change = Some(Change::Rewind(prompts, None)),
        None => {
            done.notice =
                "Use /rewind or /rewind <1–200 earlier prompts>. Files stay unchanged.".into();
        }
    }
}

pub(super) fn reconcile(done: &mut Completion) {
    done.change = Some(Change::Reconcile);
}

pub(super) fn resume(target: &str, done: &mut Completion) {
    done.change = Some(Change::Resume(
        match grapt_client::wire::session_id(target) {
            Ok(id) => Target::Id(id),
            Err(_) => Target::Title(target.to_owned()),
        },
    ));
}

pub(super) fn file_undo(command: &str, done: &mut Completion) {
    match command {
        "/undo" => done.change = Some(Change::Undo),
        "/undo apply" => done.change = Some(Change::UndoApply),
        _ => {
            done.notice = ClientError::NotOffered {
                what: "Use /undo to review files, then /undo apply; conversation stays unchanged",
            }
            .to_string();
        }
    }
}

pub(super) fn file_redo(command: &str, done: &mut Completion) {
    match command {
        "/redo" => done.change = Some(Change::Redo),
        "/redo apply" => done.change = Some(Change::RedoApply),
        _ => {
            done.notice = ClientError::NotOffered {
                what: "Use /redo to review re-applying the last file undo, then /redo apply; conversation stays unchanged",
            }
            .to_string();
        }
    }
}

/// Start the change `done` was planned with; settled at once when it has
/// none or cannot start.
pub(in crate::backend) fn begin<C: Connection>(
    client: &mut Client<C>,
    mut done: Completion,
) -> Turn<Changing, Completion> {
    let Some(change) = done.change.take() else {
        return Turn::Settle(done);
    };
    let stamp = client.selection_stamp();
    let (stage, first) = match change {
        Change::Create => (Stage::Create, client.prepare_create_session()),
        Change::Rename(title) => (
            Stage::Rename,
            client
                .selected()
                .cloned()
                .ok_or(ClientError::NoSelection)
                .and_then(|session| client.prepare_rename(&session, &title)),
        ),
        Change::Compact(instructions) => (
            Stage::Compact,
            client.prepare_compact(instructions.as_deref()),
        ),
        Change::Reconcile => (Stage::Reconcile, client.prepare_reconcile()),
        Change::Fork(prompts) => (Stage::Fork, client.prepare_fork(prompts)),
        Change::Rewind(prompts, shown) => (Stage::Rewind, client.prepare_rewind(prompts, shown)),
        Change::Resume(Target::Id(session)) => {
            let open = client.prepare_open(&session, stamp);
            (Stage::Resume, open)
        }
        Change::Resume(Target::Title(title)) => {
            (Stage::Find(title), client.prepare_sessions_refresh())
        }
        Change::Undo => (Stage::Undo, client.prepare_file_undo()),
        Change::UndoApply => (Stage::Undo, client.prepare_apply_file_undo()),
        Change::Redo => (Stage::Redo, client.prepare_file_redo()),
        Change::RedoApply => (Stage::Redo, client.prepare_apply_file_redo()),
    };
    let changing = Changing { stage, done, stamp };
    Turn::Step(changing, first.map(Accepted::Next))
}

impl Changing {
    /// Settle the step's answer into the completion, or go on to the
    /// change's next step.
    pub(in crate::backend) fn advance<C: Connection>(
        self,
        client: &mut Client<C>,
        result: Result<Done, ClientError>,
    ) -> Turn<Self, Completion> {
        let Self {
            stage,
            mut done,
            stamp,
        } = self;
        let next = match (stage, result) {
            (Stage::Rename, Ok(_)) => {
                let list = client.prepare_sessions_refresh().map(Accepted::Next);
                Some((Stage::Renamed, list))
            }
            // The child is entered only in the selection the fork began in;
            // otherwise it settles named, as made but not entered.
            (
                Stage::Fork,
                Ok(Done::Forked {
                    session,
                    prompt,
                    stamp: forked_in,
                }),
            ) => {
                let enter = client.prepare_enter_created(&session, forked_in);
                Some((Stage::ForkOpen { session, prompt }, enter))
            }
            (Stage::Find(title), Ok(_)) => found(client, &title, &mut done).map(|session| {
                let open = client.prepare_open(&session, stamp).map(Accepted::Next);
                (Stage::Resume, open)
            }),
            (stage, result) => {
                settle(client, stage, result, &mut done);
                None
            }
        };
        match next {
            Some((stage, next)) => Turn::Step(Self { stage, done, stamp }, next),
            None => {
                if !done.consume && done.view.is_none() && done.notice != "Connected" {
                    done.view = Some(View::Notice(done.notice.clone()));
                }
                Turn::Settle(done)
            }
        }
    }
}

/// Settle a change's last answer into its completion.
fn settle<C: Connection>(
    client: &Client<C>,
    stage: Stage,
    result: Result<Done, ClientError>,
    done: &mut Completion,
) {
    if matches!(
        stage,
        Stage::Create | Stage::ForkOpen { .. } | Stage::Resume
    ) {
        // A command that opens a Session settles in the Session it left
        // selected, even when a later read of that open failed.
        done.session = client.selected().cloned();
    }
    match (stage, result) {
        // The Session was made, but not entered: it is always named.
        (Stage::Create, Ok(Done::Made(session, why))) => done.made_unentered(&session, &why),
        (Stage::Create, Ok(entered)) => {
            done.consume = true;
            // The entered Session is the one now selected.
            if let Some(session) = done.session.clone() {
                done.effect = Effect::Made(Box::new(session));
            }
            done.notice = "New session started with the selected agent, model and effort.".into();
            unread_subagents(&entered, done);
        }
        (Stage::Renamed, listed) => {
            done.consume = true;
            done.notice = match listed {
                Ok(_) => "Session renamed.",
                Err(_) => "Session renamed; picker refresh failed. Titles may be stale.",
            }
            .into();
        }
        (Stage::Compact, Ok(_)) => {
            done.consume = true;
            done.notice = grapt_client::composer_commands::COMPACT_NOTICE.into();
        }
        (Stage::Reconcile, result) => reconciled(result, done),
        (Stage::Fork, Err(error)) => {
            done.notice = format!(
                "Fork could not be confirmed: {error}. Draft kept; check Sessions before retrying."
            );
        }
        // The picker can recover a child that did not open on its own.
        (Stage::ForkOpen { session, prompt }, opened) => {
            done.effect = Effect::Made(Box::new(session.clone()));
            let unopened = match &opened {
                Ok(Done::Made(_, why)) => Some(why.clone()),
                Ok(_) => None,
                Err(error) => Some(error.to_string()),
            };
            forked(done, &session, prompt, unopened);
            if let Ok(entered) = &opened {
                unread_subagents(entered, done);
            }
        }
        // The reopened prompt is removed from the conversation, so its
        // publication never drops it; see `Completion::keep_for`.
        (Stage::Rewind, Ok(Done::Rewound(prompt))) => {
            done.effect = Effect::Reopened;
            done.replacement = Some(prompt);
            done.notice = "Conversation rewound; files unchanged. Edit the reopened prompt and send it when ready; earlier messages reload automatically.".into();
            done.view = Some(View::Notice(done.notice.clone()));
        }
        // A failed required read is the command's failure, below; only the
        // optional subagent read may fail in a resumed Session.
        (Stage::Resume, Ok(opened)) => {
            resumed(client, done);
            unread_subagents(&opened, done);
        }
        (Stage::Undo, Ok(Done::Reported(message))) => {
            done.consume = true;
            done.view = Some(View::Text(vec!["FILE UNDO".into(), message.clone()]));
            done.notice = message;
        }
        (Stage::Redo, Ok(Done::Reported(message))) => {
            done.consume = true;
            done.view = Some(View::Text(vec!["FILE REDO".into(), message.clone()]));
            done.notice = message;
        }
        (_, Ok(_)) => {
            done.notice = "The command settled without its result; run it again.".into();
        }
        (_, Err(error)) => done.notice = error.to_string(),
    }
}

/// Name an optional subagent read that failed in a Session that opened.
fn unread_subagents(done_with: &Done, done: &mut Completion) {
    if let Done::OpenedWithoutSubagents(why) = done_with {
        done.notice = format!("{} Its subagent model was not read: {why}", done.notice);
    }
}

fn forked(
    done: &mut Completion,
    session: &SessionWireId,
    prompt: Option<String>,
    unopened: Option<String>,
) {
    done.consume = true;
    done.notice = match unopened {
        Some(error) => format!(
            "Fork {} created; reopen it from Sessions: {error}",
            grapt_client::wire::Spelled::spelled(session)
        ),
        None => {
            done.replacement = prompt;
            "Fork opened; parent and files unchanged. Edit the draft or send a new prompt.".into()
        }
    };
}

/// The one Session saved under `title`, or the notice that says why none
/// is opened. An empty title asks for the picker instead.
fn found<C: Connection>(
    client: &Client<C>,
    title: &str,
    done: &mut Completion,
) -> Option<SessionWireId> {
    // An empty title opens the picker over the fresh list.
    if title.is_empty() {
        done.view = Some(View::Sessions);
        done.consume = true;
        return None;
    }
    let mut named = client.sessions().iter().filter(|row| row.title == title);
    let selected = named.next().map(|row| row.id.clone());
    if named.next().is_some() {
        done.notice = "More than one session has that title; use /resume <session id>.".into();
        return None;
    }
    if selected.is_none() {
        done.notice = "Session not found. Use /resume to choose from available sessions.".into();
    }
    selected
}

fn resumed<C: Connection>(client: &Client<C>, done: &mut Completion) {
    done.consume = true;
    if client.agent().is_none() {
        done.notice = "Session resumed; its saved agent is unavailable.".into();
    } else if client.model().is_none() {
        done.view = Some(View::Models);
        done.notice = "Session resumed; choose an available model and effort.".into();
    } else {
        done.notice = "Session resumed with its saved model and effort.".into();
    }
}

fn reconciled(result: Result<Done, ClientError>, done: &mut Completion) {
    match result {
        Ok(Done::Reconciled(count)) => {
            done.consume = true;
            done.notice = match count {
                0 => "no lost tool runs to reconcile".into(),
                1 => "recorded 1 lost tool run as unknown; check its effect before continuing"
                    .into(),
                count => format!(
                    "recorded {count} lost tool runs as unknown; check their effects before continuing"
                ),
            };
        }
        Ok(_) => done.notice = "The reconcile settled without its count; run it again.".into(),
        Err(error) => done.notice = error.to_string(),
    }
    // Reconnection can replace the footer status. Keep this recovery
    // outcome readable until the user explicitly dismisses it.
    done.view = Some(View::Text(vec![
        "LOST TOOL RECOVERY".into(),
        done.notice.clone(),
    ]));
}
