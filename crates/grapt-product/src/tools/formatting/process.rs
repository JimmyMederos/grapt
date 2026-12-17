//! Configured argv execution through the shared bounded command owner.
use super::config::Entry;
use super::Context;
use crate::process_control::ShellRunError;
use crate::shell_environment::{Environment, EnvironmentError};
use crate::tools::{coding, paths::resolve_existing_typed};
use grapt_runtime::ToolCancellation;
use grapt_tools::local::FILE_EFFECT_MAX_BYTES;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) async fn format(
    context: &Context<'_>,
    relative: &Path,
    before: &[u8],
    entry: &Entry,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, ProcessError> {
    // Own the entire stage, including its temporary file, beyond caller drop.
    let stage = Stage {
        root: context.root.into(),
        service: context.service.into(),
        credentials: context.credentials.to_vec(),
        relative: relative.into(),
        before: before.to_vec(),
        entry: entry.clone(),
        cancellation: context.cancellation.clone(),
        deadline,
    };
    match context.process_owner {
        Some((terminals, session)) => terminals
            .shell_owners()
            .run_helper_owned(session.clone(), move |control| async move {
                stage.run(Some(&control)).await
            })
            .await
            .map_err(|error| ProcessError::ProcessOwner(Box::new(error))),
        None => stage.run(None).await,
    }
}

struct Stage {
    root: PathBuf,
    service: PathBuf,
    credentials: Vec<String>,
    relative: PathBuf,
    before: Vec<u8>,
    entry: Entry,
    cancellation: ToolCancellation,
    deadline: tokio::time::Instant,
}

impl Stage {
    async fn run(
        &self,
        control: Option<&crate::process_control::ShellControl>,
    ) -> Result<Vec<u8>, ProcessError> {
        let Self {
            root,
            service,
            credentials,
            relative,
            before,
            entry,
            cancellation,
            deadline,
        } = self;
        std::str::from_utf8(before).map_err(ProcessError::StageInputUtf8)?;
        if entry.command.is_empty() {
            return Err(ProcessError::EmptyCommand);
        }
        let suffix = relative
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{s}"))
            .unwrap_or_default();
        let parent = relative.parent().ok_or(ProcessError::TargetWithoutParent)?;
        let directory = resolve_existing_typed(
            root,
            parent.to_str().ok_or(ProcessError::ParentNotUtf8)?,
            true,
        )
        .map_err(ProcessError::PathResolution)?;
        let mut copy = tempfile::Builder::new()
            .prefix(".grapt-format-")
            .suffix(&suffix)
            .tempfile_in(&directory)
            .map_err(ProcessError::StageCreate)?;
        copy.write_all(before)
            .and_then(|()| copy.flush())
            .map_err(ProcessError::StageWrite)?;
        let environment =
            Environment::for_configured_command(service, root, credentials, &entry.environment)?;
        let program = crate::shell_environment::configured_program::resolve(
            &entry.command[0],
            root,
            &environment,
            "formatter",
        )?;
        let file = copy.path().to_str().ok_or(ProcessError::StagePathNotUtf8)?;
        let mut argv = vec![program.to_str().ok_or(ProcessError::ProgramNotUtf8)?.into()];
        argv.extend(
            entry
                .command
                .iter()
                .skip(1)
                .map(|s| s.replace("$FILE", file)),
        );
        if !entry.command.iter().skip(1).any(|s| s.contains("$FILE")) {
            argv.push(file.into());
        }
        let invoked_as =
            (!Path::new(&entry.command[0]).is_absolute()).then_some(entry.command[0].as_str());
        let result = crate::hooks::ConfiguredCommand {
            argv: &argv,
            directory: root,
            environment: &environment,
            input: &[],
            timeout_ms: 10_000,
            plugin: None,
            invoked_as,
        }
        .run(crate::hooks::helper::Control {
            owner: control,
            cancellation: Some(cancellation),
            deadline: (*deadline).min(tokio::time::Instant::now() + Duration::from_secs(10)),
        })
        .await
        .map_err(ProcessError::Command)?;
        if !result.0.success() {
            return Err(match result.0.code() {
                Some(code) => ProcessError::ExitCode(code),
                None => ProcessError::TerminatedWithoutCode,
            });
        }
        // Reopen with no-follow/nonblocking checks: formatter output may be replaced,
        // but a FIFO, link or reparse point must never become a read or publication.
        let mut after = Vec::new();
        coding::patch::open_stage(copy.path())
            .map_err(ProcessError::OutputOpen)?
            .take(FILE_EFFECT_MAX_BYTES + 1)
            .read_to_end(&mut after)
            .map_err(ProcessError::OutputRead)?;
        if after.len() as u64 > FILE_EFFECT_MAX_BYTES {
            return Err(ProcessError::OutputBound);
        }
        std::str::from_utf8(&after).map_err(ProcessError::OutputUtf8)?;
        copy.close().map_err(ProcessError::StageCleanup)?;
        Ok(after)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProcessError {
    #[error("formatter has no command; configure command argv in user settings")]
    EmptyCommand,
    #[error("formatter target has no parent")]
    TargetWithoutParent,
    #[error("formatter parent is not UTF-8")]
    ParentNotUtf8,
    #[error("formatter staging path is not UTF-8")]
    StagePathNotUtf8,
    #[error("formatter executable is not UTF-8")]
    ProgramNotUtf8,
    #[error("formatter output exceeds 1 MiB; edit retained")]
    OutputBound,
    #[error("formatter terminated without an exit code; edit retained")]
    TerminatedWithoutCode,
    #[error("formatter input is not UTF-8")]
    StageInputUtf8(#[source] std::str::Utf8Error),
    #[error("formatter sibling staging failed; edit bytes retained")]
    StageCreate(#[source] std::io::Error),
    #[error("formatter staging write failed")]
    StageWrite(#[source] std::io::Error),
    #[error("formatter output is not a readable regular file")]
    OutputOpen(#[source] std::io::Error),
    #[error("formatter output read failed")]
    OutputRead(#[source] std::io::Error),
    #[error("formatter output is not UTF-8; edit retained")]
    OutputUtf8(#[source] std::str::Utf8Error),
    #[error("formatter temporary file cleanup failed; edit bytes retained")]
    StageCleanup(#[source] std::io::Error),
    #[error("formatter exited with code {0}; edit retained")]
    ExitCode(i32),
    #[error("{0}")]
    PathResolution(#[source] crate::tools::paths::ResolveError),
    #[error("{0}")]
    Environment(#[from] EnvironmentError),
    #[error("{0}")]
    ProcessOwner(#[source] Box<ShellRunError<ProcessError>>),
    #[error("{0}")]
    Command(#[source] crate::hooks::CommandError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::TerminalRegistry;
    use std::error::Error;
    use std::sync::Arc;

    #[tokio::test]
    async fn missing_formatter_keeps_the_os_spawn_error_through_the_session_owner(
    ) -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join("work");
        let service = base.join("profile");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&service)?;
        let session = "ses_formatter_cause".parse()?;
        let terminals = Arc::new(TerminalRegistry::default());
        let (_cancel, cancellation) = ToolCancellation::channel();
        let context = Context {
            root: &root,
            service: &service,
            credentials: &[],
            settings: Ok(Default::default()),
            cancellation: &cancellation,
            process_owner: Some((&terminals, &session)),
        };
        let program = service.join("missing-executable.exe");
        let entry = Entry {
            command: vec![program.to_str().ok_or("non-UTF-8 fixture path")?.into()],
            ..Entry::default()
        };
        let error = format(
            &context,
            Path::new("file.txt"),
            b"edit retained",
            &entry,
            tokio::time::Instant::now() + Duration::from_secs(15),
        )
        .await
        .err()
        .ok_or("missing formatter ran")?;
        assert_eq!(
            error.to_string(),
            "configured helper spawn failed; check executable, directory and permissions"
        );
        assert!(
            std::iter::successors(error.source(), |&source| source.source())
                .filter_map(|source| source.downcast_ref::<std::io::Error>())
                .any(|source| source.kind() == std::io::ErrorKind::NotFound)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&program, "#!/bin/sh\nprintf repaired > \"$1\"\n")?;
            let run = || {
                format(
                    &context,
                    Path::new("file.txt"),
                    b"original",
                    &entry,
                    tokio::time::Instant::now() + Duration::from_secs(15),
                )
            };
            for _ in 0..crate::process_control::SESSION_RESOURCES {
                let failure = run().await.err().ok_or("non-executable formatter ran")?;
                assert!(
                    std::iter::successors(failure.source(), |&source| source.source())
                        .filter_map(|source| source.downcast_ref::<std::io::Error>())
                        .any(|source| source.kind() == std::io::ErrorKind::PermissionDenied),
                    "{failure}"
                );
            }
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
            assert_eq!(run().await?, b"repaired");
        }
        Ok(())
    }
}
