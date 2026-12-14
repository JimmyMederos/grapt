//! Explicit seat provisioning through the existing authenticated product APIs.
use std::time::Duration;

use grapt_api::wire::SessionCapabilityPutDto;
use grapt_api::SessionCreateRequestDto;
use grapt_types::Secret;
use serde_json::json;
use tokio::io::AsyncReadExt;

pub use crate::command::provision::ProvisionCommand;
use crate::{ApiClient, CommandFailure};

const MAX_CAPABILITY: usize = 65_536;
const INPUT_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
enum SeatInputError {
    #[error("seat selection is invalid")]
    Selection(#[source] serde_json::Error),
    #[error("Session config selector is not Unicode")]
    ConfigNotUnicode,
    #[error("Session config selector must be a bounded absolute path")]
    ConfigPath,
    #[error("capability stdin timed out")]
    TimedOut(#[source] tokio::time::error::Elapsed),
    #[error("capability stdin is unreadable")]
    Read(#[source] std::io::Error),
    #[error("capability stdin must be UTF-8")]
    NotUtf8(#[source] std::str::Utf8Error),
    #[error("capability stdin must contain one bounded capability")]
    InvalidCapability,
}

impl SeatInputError {
    fn into_command_failure(self) -> CommandFailure {
        CommandFailure::caused_by(crate::ExitClass::Usage, self)
    }
}

impl ProvisionCommand {
    fn create(&self) -> Result<SessionCreateRequestDto, SeatInputError> {
        serde_json::from_value(
            json!({"id":self.session.as_str(),"agent":self.agent.as_str(),
            "model":{"providerID":self.provider.as_str(),"id":self.model.as_str()},
            "location":{"directory":self.location}}),
        )
        .map_err(SeatInputError::Selection)
    }

    /// Never retries a write or deletes a partly provisioned Session. A new
    /// launch uses a new issuer-minted identity after a partial failure.
    pub async fn provision(
        &self,
        client: &ApiClient,
        capability: Secret<String>,
    ) -> Result<(), CommandFailure> {
        if capability.expose().is_empty()
            || capability.expose().len() > MAX_CAPABILITY
            || capability.expose().chars().any(char::is_control)
        {
            return Err("capability must be one bounded nonempty value".into());
        }
        let (identity, packet) = self.entries().map_err(|_| "launch entries are invalid")?;
        let mut binding = json!({"capability":capability.expose()});
        if let Some(path) = &self.config_path {
            binding["configPath"] = json!(path);
        }
        let capability: SessionCapabilityPutDto =
            serde_json::from_value(binding).map_err(|_| "capability is invalid")?;
        let created = client
            .create_seat(
                &self
                    .create()
                    .map_err(SeatInputError::into_command_failure)?,
            )
            .await
            .map_err(|error| CommandFailure::from(error).context("session create failed"))?;
        if created.data().get().id().get().as_inner() != &self.session {
            return Err("created session differs from the requested launch identity".into());
        }
        client
            .put_seat_entry(&self.session, "stateengine-packet", &packet)
            .await
            .map_err(|error| CommandFailure::from(error).context("packet entry failed"))?;
        client
            .put_seat_entry(&self.session, "stateengine-identity", &identity)
            .await
            .map_err(|error| CommandFailure::from(error).context("identity entry failed"))?;
        // A hostile peer may reflect the submitted secret in its error body.
        client
            .put_seat_capability(&self.session, &capability)
            .await
            .map_err(|error| {
                CommandFailure::new(
                    crate::ExitClass::from(&error),
                    "capability bind failed; repair the service binding before relaunching"
                        .to_owned(),
                )
            })?;
        Ok(())
    }
}

impl ProvisionCommand {
    /// Bind the Session config selector this launch names, before any
    /// service is contacted.
    pub(crate) fn select_config(&mut self) -> Result<(), CommandFailure> {
        self.config_path = config_selector().map_err(SeatInputError::into_command_failure)?;
        Ok(())
    }

    /// Provision through `client` with the capability read from stdin.
    pub(crate) async fn provision_from_stdin(
        &self,
        client: &ApiClient,
    ) -> Result<(), CommandFailure> {
        let capability = read_capability(tokio::io::stdin())
            .await
            .map_err(SeatInputError::into_command_failure)?;
        self.provision(client, capability).await
    }
}

fn config_selector() -> Result<Option<String>, SeatInputError> {
    selected_path(
        std::env::var_os("GRAPT_CONFIG")
            .or_else(|| std::env::var_os(crate::branding_compat::PRE_RENAME_CONFIG_ENV)),
        std::env::var_os(crate::branding_compat::LEGACY_CONFIG_ENV),
    )
}

fn selected_path(
    modern: Option<std::ffi::OsString>,
    legacy: Option<std::ffi::OsString>,
) -> Result<Option<String>, SeatInputError> {
    let selected = modern.or(legacy);
    selected
        .map(|raw| {
            let value = raw
                .into_string()
                .map_err(|_| SeatInputError::ConfigNotUnicode)?;
            if value.is_empty()
                || value.len() > 4096
                || value.chars().any(char::is_control)
                || ![grapt_types::Platform::Posix, grapt_types::Platform::Windows]
                    .into_iter()
                    .any(|platform| grapt_types::LocationRef::on(platform, &value, None).is_ok())
            {
                return Err(SeatInputError::ConfigPath);
            }
            Ok(value)
        })
        .transpose()
}

async fn read_capability(
    input: impl tokio::io::AsyncRead + Unpin,
) -> Result<Secret<String>, SeatInputError> {
    let mut raw = Vec::new();
    // One overflow byte beyond the longest valid line (capability + CRLF)
    // prevents a valid prefix from concealing trailing input at the bound.
    tokio::time::timeout(
        INPUT_WAIT,
        input
            .take((MAX_CAPABILITY + 3) as u64)
            .read_to_end(&mut raw),
    )
    .await
    .map_err(SeatInputError::TimedOut)?
    .map_err(SeatInputError::Read)?;
    stdin_capability(raw)
}

fn stdin_capability(raw: Vec<u8>) -> Result<Secret<String>, SeatInputError> {
    let raw =
        String::from_utf8(raw).map_err(|error| SeatInputError::NotUtf8(error.utf8_error()))?;
    let value = raw.strip_suffix('\n').unwrap_or(&raw);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if value.is_empty() || value.len() > MAX_CAPABILITY || value.chars().any(char::is_control) {
        return Err(SeatInputError::InvalidCapability);
    }
    Ok(Secret::new(value.to_owned()))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
impl From<SeatInputError> for String {
    fn from(error: SeatInputError) -> Self {
        error.to_string()
    }
}
