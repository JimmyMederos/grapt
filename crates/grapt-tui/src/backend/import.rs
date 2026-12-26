//! One bounded import job keeps filesystem and HTTP work off the protocol loop.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
use super::{commands, first_prompt::Submissions, CommandId};
use crate::{command_pane::Pane, config::Config};
use grapt_cli::{
    command::import::{ImportCommand, ImportKind, ImportScope, ImportSource},
    CliLimits,
};
use grapt_client::{wire::SessionWireId, Client, Connection};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, SyncSender},
};

#[derive(Clone, PartialEq, Eq)]
struct Selection {
    directory: String,
    root: PathBuf,
    sources: Vec<ImportSource>,
}
/// What a finished job reports.
struct Report {
    rows: Vec<String>,
    /// How many leading rows cover the commands the import lets run.
    commands: usize,
    success: bool,
}
impl Report {
    fn failed(reason: &str) -> Self {
        Self {
            rows: vec![reason.into()],
            commands: 0,
            success: false,
        }
    }
}
struct Pending {
    result: Receiver<Report>,
    _worker: Option<crate::worker_runtime::Worker>,
    selection: Selection,
    text: String,
    session: Option<SessionWireId>,
    apply: bool,
    /// The command that started the job, kept until its result settles.
    origin: CommandId,
}
#[derive(Default)]
pub(super) struct Import {
    pending: Option<Pending>,
    preview: Option<Selection>,
}

pub(super) fn matches(text: &str) -> bool {
    grapt_client::composer_commands::argument(text, "/import").is_some()
}

impl Import {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn start<C: Connection>(
        &mut self,
        client: &Client<C>,
        config: &Config,
        text: String,
        wake: SyncSender<()>,
        (ready, origin): (bool, CommandId),
    ) -> commands::Completion {
        let mut done = commands::Completion::new(&text);
        done.session = client.selected().cloned();
        let request = (|| {
            if self.busy() {
                return Err("An import is already running; draft kept.");
            }
            if !ready {
                return Err("Use /import when the service is connected and this session is idle.");
            }
            let words: Vec<_> = text.split_whitespace().skip(1).collect();
            let (sources, apply) = match words.as_slice() {
                [] => (vec![ImportSource::Claude, ImportSource::Codex], false),
                ["claude"] => (vec![ImportSource::Claude], false),
                ["codex"] => (vec![ImportSource::Codex], false),
                ["apply"] => (
                    self.preview
                        .as_ref()
                        .ok_or("Preview with /import before applying.")?
                        .sources
                        .clone(),
                    true,
                ),
                _ => return Err("Use /import [claude|codex] to preview, then /import apply."),
            };
            let directory = client
                .form_location()
                .ok_or("Select a workspace before importing.")?
                .directory;
            let selection = Selection {
                directory,
                root: config.root.clone(),
                sources,
            };
            if apply && self.preview.as_ref() != Some(&selection) {
                return Err("Workspace changed; run /import again before applying.");
            }
            Ok((selection, apply))
        })();
        let (selection, apply) = match request {
            Ok(request) => request,
            Err(error) => {
                done.notice = error.into();
                return done;
            }
        };
        let (sender, result) = mpsc::sync_channel(1);
        let selected = selection.clone();
        let runtime = config.runtime.clone();
        let spawned = crate::worker_runtime::Worker::spawn("tui-import", move |stop| {
            let report = match crate::worker_runtime::WorkerRuntime::new(runtime) {
                Ok(runtime) => runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = stop => Report::failed("Import interrupted."),
                        result = run(&selected, apply) => result,
                        _ = tokio::time::sleep(std::time::Duration::from_secs(120)) => Report::failed("Import timed out; earlier items may have been imported. Preview again before retrying."),
                    }
                }),
                Err(_) => Report::failed("Import worker could not start."),
            };
            let _ = sender.send(report);
            let _ = wake.try_send(());
        });
        let Ok(worker) = spawned else {
            done.notice = "Import worker could not start; draft kept.".into();
            return done;
        };
        self.preview = None;
        self.pending = Some(Pending {
            result,
            _worker: Some(worker),
            selection,
            text,
            session: client.selected().cloned(),
            apply,
            origin,
        });
        done.notice = if apply {
            "Importing selected setup…"
        } else {
            "Reading import preview…"
        }
        .into();
        done
    }

    pub(super) fn advance(&mut self, submissions: &mut Submissions) -> Option<String> {
        if submissions.command.is_some() {
            return None;
        }
        let pending = self.pending.as_ref()?;
        let Report {
            mut rows,
            commands,
            mut success,
        } = match pending.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Report::failed("Import worker stopped; inspect earlier items before retrying.")
            }
        };
        let pending = self.pending.take()?;
        let mut done = commands::Completion::new(&pending.text);
        done.session = pending.session;
        let mut hidden = false;
        if success && !pending.apply {
            rows.insert(commands, "Close this pane, then /import apply to import the selected sources. Existing declarations win; imported hooks and local MCP servers run the commands shown above in every project.".into());
            // A command nobody could read is not one anybody agreed to.
            hidden = !Pane::shows_all(&rows[..=commands]);
            success = !hidden;
            if success {
                self.preview = Some(pending.selection);
            }
        }
        done.consume = success;
        done.notice = if hidden {
            "This preview is too long to show every command, so /import apply is refused. Use `grapt import` in a shell to review them. Draft kept."
        } else if success {
            if pending.apply {
                "Import finished. Reopen the session to reload setup."
            } else {
                "Import preview ready; no setup written."
            }
        } else {
            "Import stopped; see the result. Draft kept."
        }
        .into();
        done.view = Some(commands::View::Text(rows));
        let notice = done.notice.clone();
        submissions.command = Some((pending.origin, done));
        Some(notice)
    }
}

/// What to import, in the order it is shown and applied: commands first, so
/// nothing long pushes them out of view, and the repository's files last, so
/// they cannot stop the user's own.
fn steps(sources: &[ImportSource]) -> Vec<(ImportScope, ImportKind, ImportSource)> {
    let mut steps = Vec::new();
    for scope in [ImportScope::User, ImportScope::Repository] {
        for kind in [
            ImportKind::Mcp,
            ImportKind::Hooks,
            ImportKind::Instructions,
            ImportKind::Skills,
        ] {
            for source in sources {
                let unsupported = kind == ImportKind::Hooks && *source == ImportSource::Codex;
                if !unsupported && (scope == ImportScope::User || !kind.runs_commands()) {
                    steps.push((scope, kind, *source));
                }
            }
        }
    }
    steps
}

async fn run(selection: &Selection, apply: bool) -> Report {
    let mut rows = vec![format!(
        "IMPORT {}",
        if apply {
            "APPLY"
        } else {
            "PREVIEW — no setup written"
        }
    )];
    let mut commands = rows.len();
    let mut success = true;
    let limits = CliLimits::production();
    for (scope, kind, source) in steps(&selection.sources) {
        let command = ImportCommand {
            kind,
            source,
            service_root: Some(selection.root.clone()),
            directory: Some(selection.directory.clone()),
            scope: Some(scope),
            apply,
        };
        match grapt_cli::migration::run(command, limits).await {
            Ok(report) => rows.extend(report),
            // Straight after the commands, where a long listing cannot bury it.
            Err((_, reason)) if scope == ImportScope::Repository => rows.insert(
                commands,
                format!(
                    "not imported: repository {} from {}: {reason}",
                    kind.label(),
                    source.label()
                ),
            ),
            Err((_, reason)) => {
                rows.push(format!("{} {}: {reason}", source.label(), kind.label()));
                success = false;
                if apply {
                    rows.push(
                        "Earlier items may have been imported; no later items were applied.".into(),
                    );
                    break;
                }
            }
        }
        if kind.runs_commands() {
            commands = rows.len();
        }
    }
    // Agents are used where they are, so this only reports: nothing imported
    // depends on it, and a repository's broken agent file blocks nothing.
    if (success || !apply) && selection.sources.contains(&ImportSource::Claude) {
        match grapt_cli::migration::agents::report(&selection.root, &selection.directory, limits)
            .await
        {
            Ok(report) => rows.extend(report),
            Err(reason) => rows.push(format!("agents not reported: {reason}")),
        }
    }
    Report {
        rows,
        commands,
        success,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn import_apply_requires_a_preview_and_stays_out_of_model_submission() {
        let client = Client::new(
            grapt_client::ContractDouble::new(),
            grapt_client::Bounds::PRODUCTION,
        );
        let config = Config {
            root: "/unused-import-profile".into(),
            directory: None,
            session: None,
            expected: None,
            reasoning_effort: None,
            light: false,
            notifications: false,
            prompt: None,
            preset: None,
            runtime: None,
            service: None,
        };
        let (wake, _ready) = mpsc::sync_channel(1);
        let mut imports = Import::default();
        let origin = crate::backend::CommandId::TEST;
        let done = imports.start(
            &client,
            &config,
            "/import apply".into(),
            wake,
            (true, origin),
        );
        assert!(done.notice.contains("Preview with /import"));
        assert!(!done.consume);
        assert!(!imports.busy());
        assert!(!super::super::commands::submits_prompt("/import"));
        assert!(!super::super::commands::submits_prompt("/import apply"));
        assert!(!matches("/important"));
    }

    #[test]
    fn a_preview_arms_apply_only_when_every_command_is_shown() -> Result<(), &'static str> {
        let steps = steps(&[ImportSource::Claude, ImportSource::Codex]);
        let commands = steps.iter().take_while(|step| step.1.runs_commands());
        assert_eq!(commands.count(), 3);
        assert_eq!(
            steps.iter().filter(|step| step.1.runs_commands()).count(),
            3
        );
        let long = || vec!["  runs \"x\"".to_owned(); 10_000];
        let wide = vec!["\u{1b}".repeat(60_000)];
        for (rows, commands, armed) in
            [(long(), 1, true), (long(), 10_000, false), (wide, 1, false)]
        {
            let (sender, result) = mpsc::sync_channel(1);
            let mut imports = Import {
                pending: Some(Pending {
                    result,
                    _worker: None,
                    selection: Selection {
                        directory: "/clone".into(),
                        root: "/profile".into(),
                        sources: vec![ImportSource::Claude],
                    },
                    text: "/import".into(),
                    session: None,
                    apply: false,
                    origin: crate::backend::CommandId::TEST,
                }),
                preview: None,
            };
            let success = true;
            sender
                .send(Report {
                    rows,
                    commands,
                    success,
                })
                .map_err(|_| "report")?;
            let mut submissions = Submissions::default();
            let notice = imports.advance(&mut submissions).ok_or("notice")?;
            assert_eq!(imports.preview.is_some(), armed, "{notice}");
            assert_eq!(notice.contains("apply is refused"), !armed, "{notice}");
        }
        Ok(())
    }
}
