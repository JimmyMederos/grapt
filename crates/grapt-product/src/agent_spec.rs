//! Shared agent definition model, identity rules and markdown format parsers,
//! layered below both `plugins` and `agent_definitions`.
pub(crate) mod claude;
pub(crate) mod claude_plugin;
pub(crate) mod files;

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::{json, Value};

/// Composed identities accepted by explicit ID, not the default selection.
pub(crate) const PRODUCTION_AGENT_IDS: &[&str] = &["agt_live_headless1"];

pub(crate) fn composed_agent_ids() -> impl Iterator<Item = &'static str> {
    PRODUCTION_AGENT_IDS
        .iter()
        .chain(crate::fixture_seam::TESTKIT_AGENT_IDS)
        .copied()
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Primary,
    Subagent,
    #[default]
    All,
}

impl Mode {
    pub(crate) fn permits(self, child: bool) -> bool {
        self == Self::All
            || if child {
                self == Self::Subagent
            } else {
                self == Self::Primary
            }
    }

    pub(crate) fn narrow(self, requested: Self, name: &str) -> Result<Self, String> {
        match (self, requested) {
            (Self::All, mode) | (mode, Self::All) => Ok(mode),
            (left, right) if left == right => Ok(left),
            (previous, requested) => Err(format!(
                "agent {name} mode {} conflicts with inherited {}; set its mode to {} or all in this source",
                requested.spell(), previous.spell(), previous.spell()
            )),
        }
    }

    pub(crate) fn spell(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Subagent => "subagent",
            Self::All => "all",
        }
    }
}

/// The provider/model shape every admitted model reference shares.
pub(crate) fn provider_model(model: &str) -> Option<(String, String)> {
    let (provider, id) = model.split_once('/')?;
    if provider.is_empty()
        || id.is_empty()
        || model.len() > 512
        || model.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((provider.to_owned(), id.to_owned()))
}

#[derive(Clone, Debug)]
pub(crate) struct Definition {
    pub name: String,
    pub description: String,
    pub developer_instructions: String,
    pub(crate) model: Option<String>,
    pub tools: Option<BTreeSet<String>>,
    pub(crate) color: Option<String>,
    pub mode: Mode,
    pub steps: Option<std::num::NonZeroU32>,
    pub disabled: bool,
    pub(crate) hidden: bool,
}

impl Definition {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.name) || composed_agent_ids().any(|id| id == self.name) {
            return Err("agent name must use a bounded role name or plugin:role and must not replace a composed identity".into());
        }
        if self.description.trim().is_empty() || self.description.len() > 1024 {
            return Err("agent description must contain text and fit within 1024 bytes".into());
        }
        if self.developer_instructions.trim().is_empty()
            || self.developer_instructions.len() > 48 * 1024
        {
            return Err(
                "agent developer_instructions must contain text and fit within 48 KiB".into(),
            );
        }
        let _ = self.model()?;
        if self.color.as_deref().is_some_and(|color| {
            ![
                "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
            ]
            .contains(&color)
        }) {
            return Err("agent color must name a supported display color".into());
        }
        if let Some(tools) = &self.tools {
            if tools.len() > 256
                || tools.iter().any(|tool| {
                    tool.is_empty()
                        || tool.len() > 256
                        || !tool
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
                })
            {
                return Err("agent tools must be at most 256 exact tool names".into());
            }
        }
        Ok(())
    }

    pub fn model(&self) -> Result<Option<Value>, String> {
        self.model
            .as_deref()
            .map(|model| {
                let (provider, id) =
                    provider_model(model).ok_or("agent model must be provider/model")?;
                Ok(json!({"providerID":provider,"id":id}))
            })
            .transpose()
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    if let Some((plugin, role)) = name.split_once(':') {
        name.len() <= 512
            && grapt_plugin::claude::Name::new(plugin).is_ok()
            && role
                .split(':')
                .all(|segment| grapt_plugin::claude::Name::new(segment).is_ok())
    } else {
        plain_name(name)
    }
}

pub(crate) fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}
