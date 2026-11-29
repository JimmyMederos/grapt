//! Slash commands that change a Session or recover its durable effects.
//! Apache-2.0, Copyright 2025 OpenAI (licenses/openai-codex/).
use super::{Completion, View};
use grapt_client::{composer_commands::argument, Client, Connection};

pub(super) fn create<C: Connection>(client: &mut Client<C>, text: &str, done: &mut Completion) {
    let command = text.trim();
    if matches!(command, "/new" | "/clear") {
        done.finish(client.create_session().map(|_| ()));
        if done.consume {
            done.notice = "New session started with the selected agent, model and effort.".into();
        }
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

pub(super) fn compact<C: Connection>(client: &mut Client<C>, text: &str, done: &mut Completion) {
    let instructions = argument(text, "/compact").unwrap_or_default().trim();
    done.finish(
        client.compact_with_instructions((!instructions.is_empty()).then_some(instructions)),
    );
    if done.consume {
        done.notice = grapt_client::composer_commands::COMPACT_NOTICE.into();
    }
}

pub(super) fn rename<C: Connection>(client: &mut Client<C>, text: &str, done: &mut Completion) {
    let title = argument(text, "/rename").unwrap_or_default().trim();
    if title.is_empty() {
        done.notice = "Use /rename <session title>.".into();
    } else {
        done.finish(client.rename(title));
        if done.consume {
            done.notice = match client.refresh_sessions() {
                Ok(()) => "Session renamed.",
                Err(_) => "Session renamed; picker refresh failed. Titles may be stale.",
            }
            .into();
        }
    }
}

pub(super) fn fork<C: Connection>(client: &mut Client<C>, text: &str, done: &mut Completion) {
    let args = argument(text, "/fork").unwrap_or_default().trim();
    let prompts = if args.is_empty() {
        Some(None)
    } else {
        args.parse::<u64>()
            .ok()
            .filter(|n| (1..=200).contains(n))
            .map(Some)
    };
    if let Some(prompts) = prompts {
        match client.fork_session(prompts) {
            Ok(fork) => {
                done.consume = true;
                done.replacement = if fork.attachment_error.is_none() {
                    fork.prompt
                } else {
                    None
                };
                done.notice = match fork.attachment_error {
                    Some(error) => format!("Fork {} created; reopen it from Sessions: {error}", grapt_client::wire::Spelled::spelled(&fork.session)),
                    None => "Fork opened; parent and files unchanged. Edit the draft or send a new prompt.".into(),
                };
            }
            Err(error) => {
                done.notice = format!(
                "Fork could not be confirmed: {error}. Draft kept; check Sessions before retrying."
            )
            }
        }
    } else {
        done.notice = "Use /fork or /fork <1–200 earlier prompts>.".into();
    }
}

pub(super) fn rewind<C: Connection>(client: &mut Client<C>, text: &str, done: &mut Completion) {
    let value = argument(text, "/rewind").unwrap_or_default().trim();
    let prompts = if value.is_empty() {
        Some(1)
    } else {
        value.parse::<u64>().ok()
    };
    if let Some(prompts) = prompts.filter(|count| (1..=200).contains(count)) {
        match client.rewind(prompts) {
            Ok(edit) => {
                done.replacement = Some(edit.prompt);
                done.notice = match edit.history {
                    grapt_client::client::RewindHistory::Refreshed =>
                        "Conversation rewound; files unchanged. Edit the reopened prompt and send it when ready.".into(),
                    grapt_client::client::RewindHistory::Recovering =>
                        "Conversation rewound; files unchanged. Earlier messages reload automatically; keep editing.".into(),
                    grapt_client::client::RewindHistory::Failed(reason) =>
                        format!("Conversation rewound; files unchanged. History refresh failed: {reason}. Reopen the session."),
                };
                done.view = Some(View::Notice(done.notice.clone()));
            }
            Err(error) => done.notice = error.to_string(),
        }
    } else {
        done.notice =
            "Use /rewind or /rewind <1–200 earlier prompts>. Files stay unchanged.".into();
    }
}

pub(super) fn reconcile<C: Connection>(client: &mut Client<C>, done: &mut Completion) {
    match client.reconcile_effects() {
        Ok(count) => {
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
        Err(error) => done.notice = error.to_string(),
    }
    // Reconnection can replace the footer status. Keep this recovery
    // outcome readable until the user explicitly dismisses it.
    done.view = Some(View::Text(vec![
        "LOST TOOL RECOVERY".into(),
        done.notice.clone(),
    ]));
}
