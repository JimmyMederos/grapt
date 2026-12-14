//! `session provision`: the launch a seat is provisioned from, validated
//! when parsed so a malformed launch never reaches the service.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use grapt_api::wire::InstructionEntryPutDto;
use grapt_types::{AgentId, ModelId, ProviderId, SessionId};
use serde_json::Value;

use crate::CommandError;

pub(crate) const MAX_ENTRY: usize = 16_384;

/// Why a Session config selector cannot bind to a launch.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigSelectorError {
    #[error("Session config selector is not Unicode")]
    NotUnicode,
    #[error("Session config selector must be a bounded absolute path")]
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionCommand {
    service_root: PathBuf,
    session: SessionId,
    agent: AgentId,
    provider: ProviderId,
    model: ModelId,
    location: String,
    identity: String,
    packet: String,
    config_path: Option<String>,
}

impl ProvisionCommand {
    pub(crate) fn parse(arguments: &[String]) -> Result<Self, CommandError> {
        if arguments.first().map(String::as_str) != Some("provision") || arguments.len() != 15 {
            return Err(CommandError::UnknownOption("session provision requires --service, --session, --agent, --model, --location, --identity-entry and --packet-entry".into()));
        }
        let mut values = BTreeMap::new();
        for pair in arguments[1..].chunks_exact(2) {
            let key = pair[0].as_str();
            let name = match key {
                "--service" => "--service",
                "--session" => "--session",
                "--agent" => "--agent",
                "--model" => "--model",
                "--location" => "--location",
                "--identity-entry" => "--identity-entry",
                "--packet-entry" => "--packet-entry",
                _ => return Err(CommandError::UnknownOption(key.to_owned())),
            };
            let value = pair[1].as_str();
            let maximum = if matches!(key, "--identity-entry" | "--packet-entry") {
                MAX_ENTRY
            } else {
                8192
            };
            if value.is_empty() || value.len() > maximum || value.chars().any(char::is_control) {
                return Err(CommandError::UnknownOption(format!(
                    "{name} must be a bounded nonempty value without control characters"
                )));
            }
            if values.insert(name, value).is_some() {
                return Err(CommandError::Duplicate(name));
            }
        }
        let get = |key: &'static str| {
            values
                .get(key)
                .copied()
                .ok_or(CommandError::MissingValue(key))
        };
        let (provider, model) = get("--model")?
            .split_once('/')
            .ok_or_else(|| CommandError::UnknownOption("--model requires provider/model".into()))?;
        let command = Self {
            service_root: PathBuf::from(get("--service")?),
            session: get("--session")?
                .parse()
                .map_err(|_| CommandError::InvalidSession)?,
            agent: AgentId::new(get("--agent")?)
                .ok_or_else(|| CommandError::UnknownOption("invalid --agent".into()))?,
            provider: ProviderId::new(provider)
                .ok_or_else(|| CommandError::UnknownOption("invalid provider".into()))?,
            model: ModelId::new(model)
                .ok_or_else(|| CommandError::UnknownOption("invalid model".into()))?,
            location: get("--location")?.to_owned(),
            identity: get("--identity-entry")?.to_owned(),
            packet: get("--packet-entry")?.to_owned(),
            config_path: None,
        };
        command.entries().map_err(|_| {
            CommandError::UnknownOption(
                "identity and packet entries must be valid launch JSON objects".into(),
            )
        })?;
        Ok(command)
    }

    pub(crate) fn service_root(&self) -> &Path {
        &self.service_root
    }

    pub(crate) fn session(&self) -> &SessionId {
        &self.session
    }

    pub(crate) fn agent(&self) -> &AgentId {
        &self.agent
    }

    pub(crate) fn provider(&self) -> &ProviderId {
        &self.provider
    }

    pub(crate) fn model(&self) -> &ModelId {
        &self.model
    }

    pub(crate) fn location(&self) -> &str {
        &self.location
    }

    pub(crate) fn config_path(&self) -> Option<&str> {
        self.config_path.as_deref()
    }

    /// Bind the Session config selector: the modern variable, else the
    /// legacy one. Only a bounded absolute path ever binds.
    pub(crate) fn bind_config(
        &mut self,
        modern: Option<OsString>,
        legacy: Option<OsString>,
    ) -> Result<(), ConfigSelectorError> {
        self.config_path = selected_path(modern, legacy)?;
        Ok(())
    }

    pub(crate) fn entries(&self) -> Result<(InstructionEntryPutDto, InstructionEntryPutDto), ()> {
        // Decode with the instruction DTO before inspection: parsing through
        // Value first would erase duplicate fields and defeat its closed bounds.
        let identity_entry: InstructionEntryPutDto =
            serde_json::from_str(&format!("{{\"value\":{}}}", self.identity)).map_err(|_| ())?;
        let packet_entry: InstructionEntryPutDto =
            serde_json::from_str(&format!("{{\"value\":{}}}", self.packet)).map_err(|_| ())?;
        let identity = identity_entry.value().as_value().ok_or(())?.value();
        let packet = packet_entry.value().as_value().ok_or(())?.value();
        if identity.get("scope").and_then(Value::as_str) != Some("project")
            || !["project_id", "agent_id"].iter().all(|key| {
                identity
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty() && value.len() <= 256)
            })
            || identity
                .get("mail_transport_protocol")
                .and_then(Value::as_str)
                != Some("remote-seat-mail-transport/v2")
            || packet.get("state").and_then(Value::as_str) != Some("written")
            || !packet.is_object()
        {
            return Err(());
        }
        Ok((identity_entry, packet_entry))
    }
}

pub(crate) fn selected_path(
    modern: Option<OsString>,
    legacy: Option<OsString>,
) -> Result<Option<String>, ConfigSelectorError> {
    let selected = modern.or(legacy);
    selected
        .map(|raw| {
            let value = raw
                .into_string()
                .map_err(|_| ConfigSelectorError::NotUnicode)?;
            if value.is_empty()
                || value.len() > 4096
                || value.chars().any(char::is_control)
                || ![grapt_types::Platform::Posix, grapt_types::Platform::Windows]
                    .into_iter()
                    .any(|platform| grapt_types::LocationRef::on(platform, &value, None).is_ok())
            {
                return Err(ConfigSelectorError::Path);
            }
            Ok(value)
        })
        .transpose()
}
