//! One contained language-server exchange, retained by its session process owner.
use super::{config, protocol, Context, Document};
use crate::dogfood::shell_environment::Environment;
use crate::dogfood::tools::configured_process;
use grapt_runtime::ToolCancellation;
use serde_json::Value;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};

pub(super) async fn collect(
    context: &Context<'_>,
    entry: &config::Entry,
    documents: &[Document],
    deadline: tokio::time::Instant,
) -> Result<Vec<Value>, ProcessError> {
    let stage = Stage {
        root: context.root.into(),
        service: context.service.into(),
        credentials: context.credentials.to_vec(),
        entry: entry.clone(),
        documents: documents.to_vec(),
        cancellation: context.cancellation.clone(),
        deadline,
    };
    match context.process_owner {
        Some((terminals, session)) => {
            configured_process::run_owned(terminals, session.clone(), move |control| async move {
                stage.run(Some(&control)).await
            })
            .await
            .map_err(|error| ProcessError::ProcessOwner(Box::new(error)))
        }
        None => stage.run(None).await,
    }
}

struct Stage {
    root: PathBuf,
    service: PathBuf,
    credentials: Vec<String>,
    entry: config::Entry,
    documents: Vec<Document>,
    cancellation: ToolCancellation,
    deadline: tokio::time::Instant,
}

impl Stage {
    async fn run(
        &self,
        control: Option<&crate::dogfood::process_control::ShellControl>,
    ) -> Result<Vec<Value>, ProcessError> {
        let Self {
            root,
            service,
            credentials,
            entry,
            documents,
            cancellation,
            deadline,
        } = self;
        let environment =
            Environment::for_configured_command(service, root, credentials, &entry.environment)
                .map_err(ProcessError::Environment)?;
        let (program, arguments) = entry
            .command
            .split_first()
            .ok_or(ProcessError::MissingCommand)?;
        let image = crate::dogfood::shell_environment::configured_program::resolve(
            program,
            root,
            &environment,
            "LSP",
        )
        .map_err(ProcessError::ProgramResolution)?;
        let mut command = tokio::process::Command::new(image);
        #[cfg(unix)]
        if !Path::new(program).is_absolute() {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().arg0(program);
        }
        command
            .args(arguments)
            .current_dir(root)
            .env_clear()
            .envs(environment.iter())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        grapt_service::launcher_environment::scrub(command.as_std_mut());
        let (status, results) = crate::dogfood::hooks::helper::run(
            command,
            crate::dogfood::hooks::helper::Control {
                owner: control,
                cancellation: Some(cancellation),
                deadline: *deadline,
            },
            |mut stdin, stdout, stderr| async move {
                let (results, ()) = tokio::try_join!(
                    async {
                        protocol::collect(
                            &mut stdin,
                            stdout,
                            root,
                            &entry.initialization,
                            documents,
                        )
                        .await
                        .map_err(ExchangeError::Protocol)
                    },
                    drain(stderr),
                )?;
                Ok(results)
            },
        )
        .await?;
        if !status.success() {
            return Err(ProcessError::UnsuccessfulExit(status.code()));
        }
        Ok(results)
    }
}

async fn drain(mut stream: impl AsyncRead + Unpin) -> Result<(), ExchangeError> {
    let mut buffer = [0; 4096];
    let mut total = 0;
    loop {
        let count = stream
            .read(&mut buffer)
            .await
            .map_err(ExchangeError::StderrRead)?;
        if count == 0 {
            return Ok(());
        }
        total += count;
        if total > 16384 {
            return Err(ExchangeError::StderrBound);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProcessError {
    #[error("LSP reached its four-server/10-second call bound; remaining diagnostics unavailable")]
    ServerBudget,
    #[error("LSP command is absent; configure command argv in user settings")]
    MissingCommand,
    #[error("LSP exited unsuccessfully after diagnostics (code {0:?}); edit retained")]
    UnsuccessfulExit(Option<i32>),
    #[error("{0}")]
    Environment(String),
    #[error("{0}")]
    ProgramResolution(String),
    #[error("{0}")]
    ProcessOwner(#[source] Box<configured_process::OwnedError<ProcessError>>),
    #[error("{0}")]
    Helper(#[from] crate::dogfood::hooks::helper::HelperError<ExchangeError>),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ExchangeError {
    #[error("LSP stderr read failed")]
    StderrRead(#[source] std::io::Error),
    #[error("LSP stderr exceeds 16384 bytes; configure a quieter server")]
    StderrBound,
    #[error("{0}")]
    Protocol(#[source] protocol::ProtocolError),
}
