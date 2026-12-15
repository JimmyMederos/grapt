//! Slash dispatch.
//! Clear-session behavior also.
//! Apache-2.0, Copyright 2025 OpenAI (licenses/openai-codex/).
//! Modified by Grapt: existing Client effects and native pickers, with
//! command completion separate from model submission and an editable init task.
use grapt_client::{
    composer_commands::{argument, INIT_PROMPT},
    Client, Connection,
};
mod catalog;
mod export;
mod grants;
mod help;
pub(super) mod inspection;
pub(super) mod mcp;
mod permissions;
mod plugin;
mod sandbox;
mod selection;
pub(super) mod session;
pub(super) mod setting;
mod worktree;

#[cfg(test)]
pub(crate) use grants::revoke_grant_now;
pub(super) use grants::{revoke_grant, Withdrawal};
pub use help::help_lines;
#[cfg(test)]
pub use help::help_lines_for;
#[derive(Debug)]
pub enum View {
    Status,
    Grants(crate::grants::Snapshot),
    Models,
    Sessions,
    Text(Vec<String>),
    Mcp {
        rows: Vec<String>,
        verbose: bool,
    },
    Notice(String),
    /// Existing wrapped result pane accompanied by a persistent recovery notice.
    NoticeText {
        notice: String,
        rows: Vec<String>,
    },
}

#[derive(Debug)]
pub struct Completion {
    pub text: String,
    pub session: Option<grapt_client::wire::SessionWireId>,
    pub consume: bool,
    pub replacement: Option<String>,
    pub view: Option<View>,
    pub notice: String,
    pub prepared_prompt: Option<String>,
    pub prepared_files: Vec<grapt_api::wire::PromptInputFileAttachmentDto>,
    /// The service accepted the prompt this command expanded to.
    pub sent: bool,
    /// The read the command lane runs before this completion settles.
    pub read: Option<inspection::Read>,
    /// The Session change the command lane runs before it settles.
    pub change: Option<session::Change>,
    /// The setting the command lane changes or reads before it settles.
    pub setting: Option<setting::Setting>,
    /// The MCP content the command lane requests before it settles.
    pub content: Option<mcp::Content>,
    /// An effect the command had that cannot be undone, kept wherever its
    /// result lands.
    pub effect: Effect,
    /// A `!command` to run directly in this Session, outside any turn.
    pub shell: Option<(grapt_client::wire::SessionWireId, String)>,
}

/// An effect a command had at the service that moving away cannot undo.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum Effect {
    #[default]
    None,
    /// The replacement is a prompt a rewind removed from the conversation:
    /// it is never dropped, even when the Session changes first.
    Reopened,
    /// The command made this Session: its draft is consumed and its notice
    /// shown, naming it, even for a view no longer shown.
    Made(Box<grapt_client::wire::SessionWireId>),
    /// The service confirmed a change, such as a setting, a file creation or
    /// a resource pin: its draft is consumed and its result kept as safety
    /// details, even for a view no longer shown.
    Applied,
}
impl Completion {
    pub(super) fn new(text: &str) -> Self {
        Self {
            text: text.into(),
            session: None,
            consume: false,
            replacement: None,
            view: None,
            notice: "Connected".into(),
            prepared_prompt: None,
            prepared_files: Vec::new(),
            sent: false,
            read: None,
            change: None,
            setting: None,
            content: None,
            effect: Effect::None,
            shell: None,
        }
    }
    /// A `!command` that could not start: nothing ran, so its draft is kept
    /// and the notice says why.
    pub(super) fn shell_not_started(&mut self, why: &grapt_client::ClientError) {
        self.consume = false;
        self.notice = format!("{why} Draft kept.");
        self.view = Some(View::Notice(self.notice.clone()));
    }
    /// Whether the command lane runs this command's steps before it settles.
    pub fn planned(&self) -> bool {
        self.read.is_some()
            || self.change.is_some()
            || self.setting.is_some()
            || self.content.is_some()
    }

    /// A queued session selection may follow the command before publication.
    /// Its snapshot and draft completion must stay with the session that ran it.
    pub fn keep_for(&mut self, session: Option<&grapt_client::wire::SessionWireId>) -> bool {
        if self.session.as_ref() == session {
            return true;
        }
        // Its prompt already reached the service: the draft was sent, and
        // navigating away never turns that into a kept draft.
        if self.sent {
            self.notice = "Prompt sent in the Session it was written for.".into();
            return false;
        }
        if self.keep_as_safety() {
            return false;
        }
        self.consume = false;
        self.replacement = None;
        // Safety details describe a prior effect, not a draft for the new
        // Session. Navigation must not discard them before publication.
        if matches!(self.view, Some(View::NoticeText { .. })) {
            return false;
        }
        // A status-only notice reports the command itself, such as a refused
        // request, never a view of the Session that ran it, so it survives.
        if !matches!(self.view, Some(View::Notice(_))) {
            self.view = None;
        }
        self.notice = "Session changed after the command; draft kept.".into();
        false
    }

    /// Take the status-only notice this result carries, if it carries one.
    pub fn take_status_notice(&mut self) -> Option<String> {
        let Some(View::Notice(notice)) = self.view.take_if(|view| matches!(view, View::Notice(_)))
        else {
            return None;
        };
        Some(notice)
    }

    /// Recast a result whose effect cannot be undone, for a Session no
    /// longer shown: a rewind's reopened prompt, which exists nowhere else,
    /// and a made Session's notice become safety details, never dropped. A
    /// made Session's draft stays consumed. False when nothing must survive.
    pub fn keep_as_safety(&mut self) -> bool {
        let reopened = self.effect == Effect::Reopened;
        if let Some(prompt) = reopened.then(|| self.replacement.take()).flatten() {
            self.consume = false;
            self.notice = "Conversation rewound in the Session it was run for; files unchanged. Reopen it to continue; its reopened prompt is below.".into();
            self.view = Some(View::NoticeText {
                notice: self.notice.clone(),
                rows: prompt.lines().map(str::to_owned).collect(),
            });
            return true;
        }
        if self.effect == Effect::Applied {
            self.replacement = None;
            let rows = match self.view.take() {
                Some(View::NoticeText { rows, .. } | View::Text(rows)) => rows,
                _ => vec![self.notice.clone()],
            };
            self.view = Some(View::NoticeText {
                notice: self.notice.clone(),
                rows,
            });
            return true;
        }
        if let Effect::Made(session) = &self.effect {
            let id = grapt_client::wire::Spelled::spelled(session.as_ref());
            let named = format!("Session {id}");
            if !self.notice.contains(id) {
                self.notice = format!("{} {named}.", self.notice);
            }
            self.replacement = None;
            self.view = Some(View::NoticeText {
                notice: self.notice.clone(),
                rows: vec![self.notice.clone(), named],
            });
            return true;
        }
        false
    }

    pub fn safety_only(&self) -> bool {
        !self.consume
            && self.replacement.is_none()
            && self.prepared_prompt.is_none()
            && matches!(self.view, Some(View::NoticeText { .. }))
    }

    /// A Session was made but not entered: it is always named, and kept
    /// wherever the result lands.
    pub(super) fn made_unentered(
        &mut self,
        session: &grapt_client::wire::SessionWireId,
        why: &str,
    ) {
        self.consume = true;
        self.notice = format!(
            "New session {} created but not opened ({why}); open it from Sessions.",
            grapt_client::wire::Spelled::spelled(session)
        );
        self.effect = Effect::Made(Box::new(session.clone()));
    }

    pub(super) fn worktree_failure(&mut self, coordinates: Vec<String>) {
        self.consume = false;
        self.replacement = None;
        let mut rows = vec!["WORKTREE REQUEST NOT COMPLETED".into()];
        rows.extend(coordinates);
        rows.push("No automatic retry. Inspect uncertain effects before continuing.".into());
        rows.extend(self.notice.lines().map(str::to_owned));
        self.view = Some(View::NoticeText {
            notice: "Worktree request requires attention; draft kept. Inspect the command result."
                .into(),
            rows,
        });
    }
}

/// Run a composer command to its end on the client's own connection,
/// including any steps the command lane would run.
#[cfg(test)]
pub(crate) fn execute_now<C: Connection>(client: &mut Client<C>, text: &str) -> Option<Completion> {
    let done = execute(client, text)?;
    super::first_prompt::Submissions::send_staged(client, done)
}

#[derive(Clone, Copy)]
enum Parsed {
    Help,
    Commands,
    Status,
    Model,
    Effort,
    Permissions,
    New,
    Resume,
    Diff,
    Context,
    Init,
    Mcp,
    Import,
    Plugin,
    Compact,
    Reconcile,
    Rename,
    Undo,
    Redo,
    Rewind,
    Fork,
    Side,
    Worktree,
    Sandbox,
    Export,
}

fn parse(text: &str) -> Option<Parsed> {
    let normalized = crate::actions::canonical(text);
    let text = normalized.as_deref().unwrap_or(text);
    let command = text.trim();
    Some(match command {
        "/help" => Parsed::Help,
        "/commands" => Parsed::Commands,
        "/status" => Parsed::Status,
        "/reconcile" => Parsed::Reconcile,
        _ if argument(text, "/import").is_some() => Parsed::Import,
        _ if argument(text, "/plugin").is_some() => Parsed::Plugin,
        _ if argument(text, "/rename").is_some() => Parsed::Rename,
        _ if argument(text, "/undo").is_some() => Parsed::Undo,
        _ if argument(text, "/redo").is_some() => Parsed::Redo,
        _ if argument(text, "/rewind").is_some() => Parsed::Rewind,
        _ if argument(text, "/fork").is_some() => Parsed::Fork,
        _ if argument(text, "/side").is_some() => Parsed::Side,
        _ if argument(text, "/worktree").is_some() => Parsed::Worktree,
        _ if argument(text, "/sandbox").is_some() => Parsed::Sandbox,
        _ if argument(text, "/export").is_some() => Parsed::Export,
        _ if argument(text, "/model").is_some() => Parsed::Model,
        _ if argument(text, "/effort").is_some() => Parsed::Effort,
        _ if argument(text, "/permissions").is_some() => Parsed::Permissions,
        _ if argument(text, "/new").is_some() || argument(text, "/clear").is_some() => Parsed::New,
        _ if argument(text, "/resume").is_some() => Parsed::Resume,
        _ if argument(text, "/diff").is_some() => Parsed::Diff,
        _ if argument(text, "/context").is_some() => Parsed::Context,
        _ if argument(text, "/init").is_some() => Parsed::Init,
        _ if command == "/mcps" || argument(text, "/mcp").is_some() => Parsed::Mcp,
        _ if argument(text, "/compact").is_some() => Parsed::Compact,
        _ => return None,
    })
}

/// Read-only commands preserve the reading window; prompts return to live history.
pub fn submits_prompt(text: &str) -> bool {
    !is_shell(text) && (text.trim() == "/init" || parse(text).is_none())
}

/// Whether `text` is a `!command` (or a bare `!`), not a `!!` literal prompt.
pub fn is_shell(text: &str) -> bool {
    text.trim_start()
        .strip_prefix('!')
        .is_some_and(|rest| !rest.starts_with('!'))
}

/// None means ordinary prompt text. Every slash command is handled here;
/// Client remains the only owner of submissions and uncertain retries.
pub fn execute<C: Connection>(client: &mut Client<C>, text: &str) -> Option<Completion> {
    dispatch(client, text, false)
}

/// Image prompts use the same command expansion, then return to Submissions
/// before any prompt effect so files and uncertain identity stay together.
pub fn prepare<C: Connection>(client: &mut Client<C>, text: &str) -> Option<Completion> {
    dispatch(client, text, true)
}

fn dispatch<C: Connection>(
    client: &mut Client<C>,
    text: &str,
    defer_prompt: bool,
) -> Option<Completion> {
    let normalized = crate::actions::canonical(text);
    let mut done =
        dispatch_normalized(client, normalized.as_deref().unwrap_or(text), defer_prompt)?;
    done.text = text.to_owned();
    Some(done)
}

fn dispatch_normalized<C: Connection>(
    client: &mut Client<C>,
    text: &str,
    defer_prompt: bool,
) -> Option<Completion> {
    // A doubled slash is an explicit literal prompt, independent of the catalog.
    let start = text.len() - text.trim_start().len();
    if text[start..].starts_with("//") {
        let mut literal = text.to_owned();
        literal.remove(start);
        let mut done = Completion::new(text);
        submit(client, &literal, &mut done);
        // Keep the escape on refusal so Enter retries the same literal text.
        return Some(done);
    }
    if let Some(command) = text[start..].strip_prefix('!') {
        return Some(bang(client, text, command));
    }
    if text[start..].starts_with('/') {
        client.enable_commands();
    }
    let Some(parsed) = parse(text) else {
        return catalog::custom(client, text, defer_prompt);
    };
    let command = text.trim();
    let mut done = Completion::new(text);
    match parsed {
        Parsed::Export => match export::plan(client, argument(text, "/export").unwrap_or_default())
        {
            Ok(target) => done.read = Some(inspection::Read::Export(target)),
            Err(error) => export::refused(&mut done, &error),
        },
        Parsed::Commands => catalog::list_commands(client, &mut done),
        Parsed::Help => {
            done.view = Some(View::Text(help_lines()));
            done.consume = true;
        }
        Parsed::Status => done.read = Some(inspection::Read::Status),
        Parsed::Model | Parsed::Effort => {
            let row = if matches!(parsed, Parsed::Model) {
                selection::model(
                    client,
                    argument(text, "/model").unwrap_or_default(),
                    &mut done,
                )
            } else {
                selection::effort(
                    client,
                    argument(text, "/effort").unwrap_or_default(),
                    &mut done,
                )
            };
            done.setting = row.map(|row| setting::Setting::Model(Box::new(row)));
        }
        Parsed::Permissions => {
            match permissions::plan(argument(text, "/permissions").unwrap_or_default()) {
                Ok(preset) => done.setting = Some(setting::Setting::Permissions(preset)),
                Err(refusal) => permissions::refuse(&mut done, refusal),
            }
        }
        Parsed::New => session::create(text, &mut done),
        Parsed::Resume => session::resume(argument(text, "/resume").unwrap_or_default(), &mut done),
        Parsed::Diff if command == "/diff" => done.read = Some(inspection::Read::Diff),
        Parsed::Diff => done.notice = "Use /diff to inspect the current workspace.".into(),
        Parsed::Context if command == "/context" => done.read = Some(inspection::Read::Context),
        Parsed::Context => {
            done.notice =
                "Use /context to inspect last-captured instructions; no disk refresh.".into();
        }
        Parsed::Init => prepare_init(client, command, &mut done),
        Parsed::Plugin => {
            plugin::run(client, text, &mut done);
        }
        Parsed::Import => {
            done.notice = "Import is available through the native workspace import flow.".into();
        }
        Parsed::Mcp => {
            mcp::dispatch(client, command, &mut done, defer_prompt);
        }
        Parsed::Compact => session::compact(text, &mut done),
        Parsed::Rename => session::rename(text, &mut done),
        Parsed::Undo => session::file_undo(command, &mut done),
        Parsed::Redo => session::file_redo(command, &mut done),
        Parsed::Side => side_question(client, text, &mut done),
        Parsed::Worktree => worktree::execute(
            client,
            argument(text, "/worktree").unwrap_or_default(),
            &mut done,
        ),
        Parsed::Sandbox => match sandbox::plan(argument(text, "/sandbox").unwrap_or_default()) {
            Ok(create) => done.setting = Some(setting::Setting::Sandbox { create }),
            Err(usage) => done.notice = usage.into(),
        },
        Parsed::Fork => session::fork(text, &mut done),
        Parsed::Rewind => session::rewind(text, &mut done),
        Parsed::Reconcile => session::reconcile(&mut done),
    }
    if !done.consume && done.view.is_none() && done.notice != "Connected" {
        done.view = Some(View::Notice(done.notice.clone()));
    }
    done.session = client.selected().cloned();
    Some(done)
}

/// `!command` runs `command` directly in the Session; `!!text` sends
/// `!text` as a prompt. A bare `!` runs nothing and keeps the draft.
fn bang<C: Connection>(client: &Client<C>, text: &str, command: &str) -> Completion {
    let mut done = Completion::new(text);
    done.session = client.selected().cloned();
    if command.starts_with('!') {
        submit(client, &text.replacen("!!", "!", 1), &mut done);
        return done;
    }
    let command = command.trim();
    let running = super::activity::selected_running(client);
    done.notice = match (&done.session, command.is_empty()) {
        (_, true) => "Type a command after !, such as !git status; use !! to send a message that starts with !. Nothing ran.".into(),
        (None, false) => "Open or start a session before running a !command; draft kept.".into(),
        (Some(_), false) if running => {
            "A turn is running; wait for it or press Esc to stop it, then run the !command. Draft kept.".into()
        }
        (Some(session), false) => {
            done.shell = Some((session.clone(), command.to_owned()));
            done.consume = true;
            format!("Running !{command}")
        }
    };
    if !done.consume {
        done.view = Some(View::Notice(done.notice.clone()));
    }
    done
}

fn prepare_init<C: Connection>(client: &Client<C>, command: &str, done: &mut Completion) {
    if command != "/init" {
        done.notice =
            "Use /init to create repository guidance without replacing an existing AGENTS.md."
                .into();
    } else {
        let prompt = INIT_PROMPT.trim_end();
        submit(client, prompt, done);
        if !done.consume {
            done.replacement = Some(prompt.into());
        }
    }
}

fn side_question<C: Connection>(client: &mut Client<C>, text: &str, done: &mut Completion) {
    let question = argument(text, "/side").unwrap_or_default().trim();
    match client.begin_side_question(question) {
        Ok(Some(answer)) => {
            done.consume = true;
            done.view = Some(View::Text(side_answer(question, answer)));
            done.notice =
                "Side answer opened; close the pane to return to the conversation.".into();
        }
        Ok(None) => done.notice = "Asking side question… draft kept.".into(),
        Err(error) => done.notice = format!("Side question failed: {error}. Draft kept."),
    }
}

/// Hand a command's task to the submission owner, which creates the draft's
/// Session and sends the prompt on the command lane.
fn submit<C: Connection>(client: &Client<C>, prompt: &str, done: &mut Completion) {
    done.prepared_prompt = Some(prompt.to_owned());
    done.session = client.selected().cloned();
}

#[cfg(test)]
mod tests;

pub(super) fn side_answer(question: &str, answer: String) -> Vec<String> {
    vec!["SIDE QUESTION · not saved".into(), question.into(), answer]
}
