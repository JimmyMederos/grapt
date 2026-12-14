//! Slash dispatch.
//! Clear-session behavior also.
//! Apache-2.0, Copyright 2025 OpenAI (licenses/openai-codex/).
//! Modified by Grapt: existing Client effects and native pickers, with
//! command completion separate from model submission and an editable init task.
use grapt_client::{
    composer_commands::{argument, INIT_PROMPT},
    view, Client, Connection,
};
mod export;
pub(super) mod inspection;
pub(super) mod mcp;
mod permissions;
mod plugin;
mod sandbox;
mod selection;
pub(super) mod session;
pub(super) mod setting;
mod worktree;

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

/// Operator effects stay on the protocol worker and bind the selected Session.
/// A grant withdrawal on the command lane: the revocation rounds, then a
/// re-read of the grant list the withdrawal is shown against.
#[derive(Debug)]
pub(super) struct Withdrawal {
    /// The revocation's outcome, once it is known.
    notice: Option<String>,
}

pub(super) fn revoke_grant<C: Connection>(
    client: &mut Client<C>,
    request: crate::grants::Request,
) -> super::step::Turn<Withdrawal, Completion> {
    if client.selected() != Some(&request.session) {
        let mut done = Completion::new("");
        done.session = client.selected().cloned();
        done.notice = "Session changed; no consent was withdrawn.".into();
        return super::step::Turn::Settle(done);
    }
    let call = client
        .prepare_grant_revoke(&request.grant)
        .map(grapt_client::Accepted::Next);
    super::step::Turn::Step(Withdrawal { notice: None }, call)
}

/// Run a composer command to its end on the client's own connection,
/// including any steps the command lane would run.
#[cfg(test)]
pub(crate) fn execute_now<C: Connection>(client: &mut Client<C>, text: &str) -> Option<Completion> {
    let done = execute(client, text)?;
    super::first_prompt::Submissions::send_staged(client, done)
}

/// Withdraw a grant to the end on the client's own connection.
#[cfg(test)]
pub(crate) fn revoke_grant_now<C: Connection>(
    client: &mut Client<C>,
    request: crate::grants::Request,
) -> Completion {
    let turn = revoke_grant(client, request);
    super::step::run(client, turn, Withdrawal::advance)
}

impl Withdrawal {
    pub(super) fn advance<C: Connection>(
        self,
        client: &mut Client<C>,
        done: Result<grapt_client::Done, grapt_client::ClientError>,
    ) -> super::step::Turn<Self, Completion> {
        let Some(notice) = self.notice else {
            let notice = match done {
                Ok(grapt_client::Done::Revoked(message)) => message,
                Ok(_) => "Revocation unconfirmed. Retry before relying on withdrawal.".into(),
                Err(error) => {
                    format!("Revocation unconfirmed: {error}. Retry before relying on withdrawal.")
                }
            };
            let call = client
                .prepare_grants_refresh()
                .map(grapt_client::Accepted::Next);
            return super::step::Turn::Step(
                Self {
                    notice: Some(notice),
                },
                call,
            );
        };
        // A read the service answered is recorded with the inventory and shown
        // in the pane's rows; one it never answered is named here.
        let notice = match done {
            Ok(_) => notice,
            Err(error) => format!("{notice} Grant list refresh failed: {error}"),
        };
        let mut completion = Completion::new("");
        completion.session = client.selected().cloned();
        completion.view = crate::grants::Snapshot::of(client, notice.clone()).map(View::Grants);
        completion.notice = notice;
        super::step::Turn::Settle(completion)
    }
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
        return custom(client, text, defer_prompt);
    };
    let command = text.trim();
    let mut done = Completion::new(text);
    match parsed {
        Parsed::Export => match export::plan(client, argument(text, "/export").unwrap_or_default())
        {
            Ok(target) => done.read = Some(inspection::Read::Export(target)),
            Err(error) => export::refused(&mut done, &error),
        },
        Parsed::Commands => list_commands(client, &mut done),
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
            mcp(client, command, &mut done, defer_prompt);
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

fn custom<C: Connection>(
    client: &mut Client<C>,
    text: &str,
    defer_prompt: bool,
) -> Option<Completion> {
    let command = text.trim().strip_prefix('/')?;
    let (name, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let mut done = Completion::new(text);
    done.session = client.selected().cloned();
    // /review is advertised with built-ins, but its server catalog owns the task.
    if crate::slash::builtin(name) && name != "review" {
        done.notice = format!("Use /{name} with the arguments shown in /help; draft kept.");
        done.view = Some(View::Notice(done.notice.clone()));
        return Some(done);
    }
    let Some(row) = client
        .commands()
        .iter()
        .find(|row| crate::actions::command_name(row) == name)
    else {
        done.notice = match client.commands_status() {
            Some(note) => format!("{note} Draft kept; use /commands to reload."),
            None => {
                format!("Unknown command /{name}. Use //{command} to send /{command} literally.")
            }
        };
        done.view = Some(View::Notice(done.notice.clone()));
        return Some(done);
    };
    if let Some(reason) = &row.unavailable {
        done.notice = format!("/{name} unavailable: {reason} ({})", row.source);
        done.view = Some(View::Notice(done.notice.clone()));
        return Some(done);
    }
    if let Some(binding) = row.mcp.clone() {
        if defer_prompt {
            done.notice = mcp::STAGED_IMAGES.into();
            done.view = Some(View::Notice(done.notice.clone()));
        } else {
            mcp::prompt(client, &binding, args.trim(), &mut done);
        }
        return Some(done);
    }
    if row.unsupported {
        done.notice = "This command requires agent/model, subtask or shell-template execution unavailable in R; draft kept.".into();
        return Some(done);
    }
    match crate::slash::expand::expand_with_paths(&row.template, args.trim(), row.claude.as_ref()) {
        Ok(prompt) => {
            if row.origin == grapt_client::wire::CommandOrigin::Builtin {
                submit(client, &prompt, &mut done);
            } else {
                // Stage these exact bytes in the existing editor. No Session or
                // provider input exists until the user closes the preview and
                // presses Enter again; catalog reloads cannot replace the task.
                let origin = match row.origin {
                    grapt_client::wire::CommandOrigin::Project => "Project",
                    _ => "User",
                };
                let mut lines = vec![format!("{origin} command /{name}"), row.source.clone(),
                    "Preview only. Esc returns to the staged draft; edit it, then Enter to send. Clear the draft to cancel.".into(), String::new()];
                lines.extend(prompt.lines().map(str::to_owned));
                if lines.len() > 8_000
                    || lines
                        .iter()
                        .map(|v| {
                            crate::transcript::markdown::literal(v)
                                .len()
                                .saturating_add(1)
                        })
                        .sum::<usize>()
                        > 60_000
                {
                    done.notice =
                        "Command expansion exceeds the complete preview bound; draft kept.".into();
                    done.view = Some(View::Notice(done.notice.clone()));
                    return Some(done);
                }
                done.view = Some(View::Text(lines));
                done.notice = "Command preview only; nothing submitted.".into();
            }
            if !done.consume {
                let mut editable = prompt;
                let start = editable.len() - editable.trim_start().len();
                if editable[start..].starts_with('/') {
                    editable.insert(start, '/');
                }
                done.replacement = Some(editable);
            }
        }
        Err(error) => done.notice = error.to_string(),
    }
    Some(done)
}

/// `/commands`: the workspace commands and their status, then a reload unless
/// the service was refused.
fn list_commands<C: Connection>(client: &mut Client<C>, done: &mut Completion) {
    let mut lines = vec!["WORKSPACE COMMANDS".into()];
    lines.extend(client.commands().iter().map(|row| {
        if let Some(reason) = &row.unavailable {
            return format!("/{} unavailable: {} ({})", row.name, reason, row.source);
        }
        format!(
            "/{} [{}]  {}{}",
            crate::actions::command_name(row),
            match row.origin {
                grapt_client::wire::CommandOrigin::Builtin => "server-owned",
                grapt_client::wire::CommandOrigin::Mcp => "MCP prompt",
                _ => "workspace template",
            },
            row.description,
            if row.unsupported {
                " (specialized execution unavailable in R)"
            } else {
                ""
            }
        )
    }));
    if let Some(note) = client.commands_status() {
        lines.push(note.into());
    }
    if !client.commands_refused() {
        lines.push("Tab completes a command. Enter runs built-ins and MCP prompts; workspace templates open a preview.".into());
        lines.push("Workspace preview: Esc back to the staged draft, edit, then Enter to send. Reloading workspace commands…".into());
        client.refresh_commands();
    }
    done.consume = true;
    done.view = Some(View::Text(lines));
}

fn mcp<C: Connection>(
    client: &mut Client<C>,
    command: &str,
    done: &mut Completion,
    defer_prompt: bool,
) {
    if mcp::content_command(client, command, done, defer_prompt) {
        return;
    }
    let legacy = command == "/mcps";
    let args = argument(command, "/mcp").unwrap_or_default();
    let verbose = args.eq_ignore_ascii_case("verbose");
    if let Some((
        action @ ("login" | "logout" | "enable" | "disable" | "reconnect" | "approve" | "revoke"),
        server,
    )) = args
        .split_once(char::is_whitespace)
        .map(|(action, server)| (action, server.trim()))
        .filter(|(_, server)| !server.is_empty())
    {
        let result = match action {
            "login" => client.begin_mcp_sign_in(server),
            "logout" => client.begin_mcp_sign_out(server),
            "enable" => client.begin_mcp_enabled(server, true),
            "disable" => client.begin_mcp_enabled(server, false),
            "approve" => client.begin_mcp_approve(server),
            "revoke" => client.begin_mcp_revoke(server),
            _ => client.begin_mcp_reconnect(server),
        };
        match result {
            Ok(Some(lines)) => {
                done.consume = true;
                done.view = Some(View::Text(lines));
            }
            Ok(None) => done.notice = "MCP operation in progress; draft kept.".into(),
            Err(error) => done.notice = error.to_string(),
        }
        return;
    }
    if !legacy && !args.is_empty() && !verbose {
        done.notice = "Use /mcp [verbose | resources <server> | read <server> <uri> | pin/unpin <server> <uri> | enable <server> | disable <server> | reconnect <server> | login <server> | logout <server> | approve <server> | revoke <server>].".into();
        return;
    }
    let result = if legacy {
        client.refresh_mcp()
    } else {
        client.refresh_mcp_inspection()
    };
    if result.is_ok() && client.mcp_catalog_pending() {
        done.notice =
            "MCP inspection in progress; startup questions remain answerable from the command palette; draft kept."
                .into();
        return;
    }
    done.consume = true;
    done.view = Some(View::Mcp {
        rows: if verbose {
            view::mcp_detail_lines(client, 120)
        } else {
            view::mcp_summary_lines(client, 120)
        },
        verbose,
    });
    if let Err(error) = result {
        done.notice = error.to_string();
    } else if !legacy && !verbose {
        done.notice =
            "Use /mcp resources <server> to browse; /mcp read <server> <uri> to add context, pin/unpin to watch updates; /help for server management."
                .into();
    }
}

pub fn help_lines() -> Vec<String> {
    help_lines_for(&crate::keybindings::Bindings::default())
}
pub fn help_lines_for(bindings: &crate::keybindings::Bindings) -> Vec<String> {
    let mut rows = crate::keybindings::help(bindings);
    rows.push(String::new());
    rows.extend(HELP.lines().map(str::to_owned));
    rows
}

const HELP: &str = "CORE COMMANDS
? — shortcuts from an empty draft
/help — commands and shortcuts
/status — session, model, account and usage
/model [provider/model [effort]] — choose a model and effort
/effort [level|default|status] — choose or inspect reasoning effort
/permissions [inspect|author|maintainer] — inspect or change session permissions
/sandbox worktree-config — preview missing Windows Git compatibility file; no writes
/sandbox worktree-config create confirm — consent to create only the exact previewed empty file
Sandbox preview expires on session change or any create attempt; opening/closing its pane is not consent.
/compact — compact before your next message
/reconcile — record lost tool runs as unknown; inspect their effects before continuing
/new or /clear — fresh session with selected choices; saved history stays
/resume [id or title] — resume saved choices; no argument opens sessions
/rename <title> — rename the selected session
/export [markdown|json] [path] — save complete selected history to a new file
/undo — review patch files; /undo apply restores the reviewed files
/redo — review re-applying the last undo; /redo apply restores the undone edits
/rewind <n> — reopen the nth most recent prompt for editing; files stay unchanged
/rewind or /checkpoints — choose an earlier prompt to rewind to, or review its file undo
/fork [n] — branch here, or before an earlier prompt and edit its copy
/side <question> — ask from this conversation without saving a turn
/worktree create <destination> [--copy <JSON array>] — detached checkout; explicit setup copies only
/worktree merge <checkout> — committed fast-forward only into selected source checkout
/worktree remove <checkout> — refuse dirty/untracked/ignored/unmerged/current/unrelated; never force
/worktree open <absolute backend checkout path> — NEW session; use create's printed path, never move the current one
Worktree paths may contain spaces or be JSON quoted. Copies are untracked/ignored files relative to repo root.
Setup copying uses guarded Unix/Windows access; unsupported platforms permit plain creation only.
Worktree failures/cancellation can leave effects: inspect checkouts and Sessions before retrying; no automatic retries.
/quit — close the terminal
/diff — read the selected workspace's changes
/plugin marketplace add <path> | /plugin install <name@marketplace>
/import [claude|codex] — preview setup; /import apply imports the previewed sources
/context — inspect last-captured instructions, not a disk refresh
/connect — connect or manage providers (Ctrl+A)
/mcp [verbose | resources <server> | read <server> <uri> | pin/unpin <server> <uri> | enable/disable/reconnect/login/logout/approve/revoke <server>] — inspect or manage servers
/mcps — list MCP servers
/init — ask the agent to prepare AGENTS.md, preserving an existing file
/commands — list or reload workspace prompt commands
/review [commit|branch|pr] — review changes; defaults to uncommitted
/help — this reference
//text — send /text literally, without command dispatch
!command — run command in the session directory now, no model turn; Esc stops it
!!text — send !text literally as a message

Enter sends / steers · Shift+Enter newline
Tab queues a plain follow-up during work; Alt+Up edits it; Alt+Delete cancels it
Up/Down recall from an empty draft · Ctrl+R searches prompt history
Wheel/PgUp/PgDn scroll transcript · Ctrl+Home first · End/Ctrl+End live tail
Ctrl+O expands/collapses a focused or latest visible diff file
Shift+Tab focuses visible tools/files · Tab cycles focused tools/files · Enter/Space toggles details
Shift+drag selects text; use the terminal's native copy action (not Ctrl+C)
F8 expands/collapses an automated prompt visible in the transcript
Alt+R checks/retries the original uncertain submission; edits stay
Esc clears tool focus or closes a picker/result; otherwise interrupts a response or opens sessions
Ctrl+C interrupts a response or clears the draft; press twice within 1.5s to exit (not copy)
Quitting stops the session's current response before closing the terminal";

#[cfg(test)]
mod tests;

pub(super) fn side_answer(question: &str, answer: String) -> Vec<String> {
    vec!["SIDE QUESTION · not saved".into(), question.into(), answer]
}
