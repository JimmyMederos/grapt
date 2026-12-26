//! Volatile foreground transport: private pipes, never a discovery root or log.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::AsyncReadExt;

use super::{reap_embedded_failure, termination_signal};
use crate::host::{Host, StartPurpose};
use crate::{ApiClient, CliLimits, CommandFailure, ConnectionChoice, ExitClass};

const READINESS_BYTES: usize = 16 * 1_024;
const READINESS_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn close(owner: &ApiClient) -> Result<(), super::acp::CloseChildError> {
    match owner.take_embedded_child().await {
        Some(child) => super::acp::close_child(child).await,
        None => Ok(()),
    }
}

#[derive(Debug, thiserror::Error)]
enum ReadinessError {
    #[error("ephemeral child has no readiness pipe")]
    MissingPipe,
    #[error("ephemeral readiness ended before a complete JSON line")]
    Read(#[source] std::io::Error),
    #[error("ephemeral readiness exceeded its finite byte bound")]
    TooLarge,
    #[error("ephemeral readiness is not the expected JSON record")]
    Decode(#[source] serde_json::Error),
    #[error("ephemeral readiness schema is not supported")]
    Schema,
    #[error("ephemeral readiness exceeded its 30-second bound")]
    TimedOut(#[source] tokio::time::error::Elapsed),
    #[error("ephemeral launch cancelled before readiness")]
    Cancelled,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Readiness {
    schema: String,
    pid: u32,
    endpoint: String,
    username: String,
    secret: String,
}

pub(super) async fn connect_ephemeral(
    connection: ConnectionChoice,
    limits: CliLimits,
    host: &Host,
    service_tier: Option<grapt_types::service_tier::ServiceTier>,
    tool_lens: Option<grapt_types::tool_lens::LensSelection>,
    context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
) -> Result<ApiClient, CommandFailure> {
    let ConnectionChoice::Embedded {
        product_binary,
        service_root,
    } = connection
    else {
        return Err(CommandFailure::caused_by(
            ExitClass::Usage,
            crate::CommandError::EphemeralTarget,
        ));
    };
    // No creation, credential renewal, registration, log opening or profile
    // migration is permitted here. Product opens only existing provider inputs.
    existing_profile(&service_root).await?;
    if uses_hosted_fast_path(service_tier, tool_lens, context_compiler) {
        if let Some(hosted) = host
            .start_service(
                service_root.clone(),
                Some(product_binary.clone()),
                StartPurpose::Ephemeral,
            )
            .await
        {
            return hosted.map_err(CommandFailure::from);
        }
    }
    let mut launch = tokio::process::Command::new(product_binary);
    grapt_service::launcher_environment::scrub(launch.as_std_mut());
    if let Some(tier) = service_tier {
        launch.env(grapt_types::service_tier::SERVICE_TIER_ENV, tier.as_str());
    }
    if let Some(lens) = tool_lens {
        launch.env(grapt_types::tool_lens::TOOL_LENS_ENV, lens.as_str());
    }
    if let Some(mode) = context_compiler {
        launch.env(
            grapt_types::request_cache::CONTEXT_COMPILER_ENV,
            mode.as_str(),
        );
    }
    let mut child = launch
        .arg("serve-ephemeral")
        .arg("--service")
        .arg(service_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            CommandFailure::caused_by(ExitClass::Child, error)
                .context("ephemeral child launch failed")
        })?;
    let ready = tokio::select! {
        ready = tokio::time::timeout(READINESS_TIMEOUT, read_ready(&mut child)) => {
            match ready {
                Ok(ready) => ready,
                Err(error) => Err(ReadinessError::TimedOut(error)),
            }
        }
        _signal = termination_signal() => {
            Err(ReadinessError::Cancelled)
        }
    };
    let ready = match ready {
        Ok(ready) => ready,
        Err(error) => {
            let failure = CommandFailure::caused_by(ExitClass::Child, error);
            return Err(reap_embedded_failure(failure, child).await);
        }
    };
    // Refuse a process that exited after publishing readiness, rather than
    // accidentally treating a reused endpoint as the owned child.
    match child.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => {
            return Err(CommandFailure::new(
                ExitClass::Child,
                format!("ephemeral child exited: {status}"),
            ));
        }
        Err(error) => {
            let failure = CommandFailure::caused_by(ExitClass::Child, error)
                .context("ephemeral child status failed");
            return Err(reap_embedded_failure(failure, child).await);
        }
    }
    match ApiClient::from_ephemeral(
        &ready.endpoint,
        ready.pid,
        ready.username,
        ready.secret,
        child,
        limits,
    ) {
        Ok(client) => Ok(client),
        Err((error, child)) => {
            let failure = CommandFailure::caused_by(ExitClass::Protocol, error);
            Err(reap_embedded_failure(failure, child).await)
        }
    }
}

async fn existing_profile(root: &Path) -> Result<(), CommandFailure> {
    const MESSAGE: &str = "--ephemeral --service must name an existing provider profile directory";
    let metadata = tokio::fs::metadata(root).await.map_err(|error| {
        CommandFailure::caused_by(ExitClass::Usage, error).with_message(MESSAGE.to_owned())
    })?;
    if metadata.is_dir() {
        Ok(())
    } else {
        Err(CommandFailure::new(ExitClass::Usage, MESSAGE.to_owned()))
    }
}

async fn read_ready(child: &mut tokio::process::Child) -> Result<Readiness, ReadinessError> {
    let mut stdout = child.stdout.take().ok_or(ReadinessError::MissingPipe)?;
    // A byte-at-a-time bounded read does not consume diagnostics or another
    // record after the one newline. No payload (including secrets) is echoed.
    let mut bytes = Vec::with_capacity(READINESS_BYTES);
    loop {
        let byte = stdout.read_u8().await.map_err(ReadinessError::Read)?;
        if byte == b'\n' {
            break;
        }
        if bytes.len() == READINESS_BYTES {
            return Err(ReadinessError::TooLarge);
        }
        bytes.push(byte);
    }
    let ready: Readiness = serde_json::from_slice(&bytes).map_err(ReadinessError::Decode)?;
    if ready.schema != "grapt.ephemeral-ready.v1" {
        return Err(ReadinessError::Schema);
    }
    Ok(ready)
}

/// Use the in-process hosted service fast path only when no per-run env
/// override needs to be forwarded. Any explicit `--tool-lens <pinned>`
/// (including `--tool-lens canonical`) stays distinct from `--tool-lens auto`
/// so benchmark control arms are never silently redirected once `auto` selects
/// model-specific lenses.
fn uses_hosted_fast_path(
    service_tier: Option<grapt_types::service_tier::ServiceTier>,
    tool_lens: Option<grapt_types::tool_lens::LensSelection>,
    context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
) -> bool {
    service_tier.is_none()
        && context_compiler.is_none()
        && !matches!(
            tool_lens,
            Some(grapt_types::tool_lens::LensSelection::Pinned(_))
        )
}

#[cfg(test)]
mod tool_lens_fast_path_tests {
    use super::uses_hosted_fast_path;
    use grapt_types::request_cache::ContextCompilerMode;
    use grapt_types::service_tier::ServiceTier;
    use grapt_types::tool_lens::{LensId, LensSelection};

    #[test]
    fn explicit_canonical_pin_bypasses_hosted_fast_path_while_auto_keeps_it() {
        assert!(uses_hosted_fast_path(None, None, None));
        assert!(uses_hosted_fast_path(None, Some(LensSelection::Auto), None));
        assert!(!uses_hosted_fast_path(
            None,
            Some(LensSelection::Pinned(LensId::Canonical)),
            None,
        ));
        assert!(!uses_hosted_fast_path(
            None,
            Some(LensSelection::Pinned(LensId::OpenAi)),
            None,
        ));
        assert!(!uses_hosted_fast_path(Some(ServiceTier::Auto), None, None));
        assert!(!uses_hosted_fast_path(
            None,
            None,
            Some(ContextCompilerMode::Baseline)
        ));
        assert!(!uses_hosted_fast_path(
            None,
            None,
            Some(ContextCompilerMode::Compiler)
        ));
    }
}
