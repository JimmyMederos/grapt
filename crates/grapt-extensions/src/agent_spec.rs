//! Shared agent definition model, identity rules and markdown format parsers,
//! layered below both `claude_plugin` and `grapt-product`'s `agent_definitions`.
pub mod claude;
pub(crate) mod claude_plugin;
pub mod configured;
pub mod files;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};

/// Composed identities accepted by explicit ID, not the default selection.
const PRODUCTION_AGENT_IDS: &[&str] = &["agt_live_headless1"];

/// Test-kit witness agent IDs, compiled only under `loopback-provider-testkit`.
/// The shipped product never publishes or accepts them.
#[cfg(feature = "loopback-provider-testkit")]
const TESTKIT_AGENT_IDS: &[&str] = &["agt_dogfood_allow"];
#[cfg(not(feature = "loopback-provider-testkit"))]
const TESTKIT_AGENT_IDS: &[&str] = &[];

#[cfg(feature = "testkit")]
pub mod testkit {
    pub const PRODUCTION_AGENT_IDS: &[&str] = super::PRODUCTION_AGENT_IDS;
}

#[derive(Debug, thiserror::Error)]
pub enum AgentSpecError {
    #[error(
        "agent {name} mode {} conflicts with inherited {}; set its mode to {} or all in this source",
        requested.spell(),
        previous.spell(),
        previous.spell()
    )]
    ModeConflict {
        name: String,
        previous: Mode,
        requested: Mode,
    },
    #[error("{0}")]
    Validation(&'static str),
    #[error("{0}")]
    Claude(#[from] grapt_plugin::ClaudeError),
    #[error("Claude plugin agent field {} is not supported yet", .0.escape_debug())]
    UnsupportedPluginField(String),
    #[error("Claude plugin agent tool {} is not supported yet", .0.escape_debug())]
    UnsupportedPluginTool(String),
    #[error("disallowedTools names a tool this harness does not offer: {0}")]
    UnsupportedDisallowedTool(String),
    #[error("{0}")]
    DocumentRefusal(String),
    #[error("{0}")]
    AuthorityPath(#[from] crate::authority_path::AuthorityPathError),
    #[error("{}: {reason}", path.display())]
    PathReason { path: PathBuf, reason: &'static str },
    #[error("{}: {source}", path.display())]
    PathError {
        path: PathBuf,
        #[source]
        source: Box<AgentSpecError>,
    },
    #[error("{}: {source}", path.display())]
    PathIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{label} {}: {source}", path.display())]
    LabeledIo {
        label: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{}: {context}: {source}", path.display())]
    CaptureIo {
        path: PathBuf,
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("{}: invalid agent Markdown: {source}", path.display())]
    Markdown {
        path: PathBuf,
        #[source]
        source: crate::catalog_markdown::ParseError,
    },
    #[error("unknown agent field {0}")]
    UnknownField(String),
    #[error("agent {0} cannot be null; omit it to inherit")]
    NullField(String),
    #[error("agent {name}: {source}")]
    FieldDecode {
        name: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "{}: linked agent directory in the project is not loaded; use a regular directory",
        .0.display()
    )]
    LinkedDirectory(PathBuf),
    #[error("{}: invalid agent TOML: {source}", path.display())]
    Toml {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("{}: {source}", path.display())]
    TomlJson {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{}: duplicate agent name in {}", path.display(), root.display())]
    DuplicateInRoot { path: PathBuf, root: PathBuf },
    #[error("{0}")]
    Config(#[from] crate::CatalogError),
    #[error("{0}")]
    Yaml(#[from] crate::catalog_yaml::YamlValueError),
}

pub const MAX_AGENTS: usize = 64;

/// Which admitted definition won a same-name conflict, for the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Builtin,
    User,
    Project,
    ClaudeUser,
    ClaudeProject,
    ClaudePlugin,
}

impl Source {
    pub fn spell(self) -> &'static str {
        match self {
            Source::Builtin => "builtin",
            Source::User => "user",
            Source::Project => "project",
            Source::ClaudeUser => "claude-user",
            Source::ClaudeProject => "claude-project",
            Source::ClaudePlugin => "claude-plugin",
        }
    }
}

/// One layer's winners, in layer order: the ceiling narrows, the source
/// follows the winner and its notes replace any lower layer's.
pub fn install_layer(
    definitions: &mut BTreeMap<String, Definition>,
    sources: &mut BTreeMap<String, Source>,
    notes: &mut BTreeMap<String, Vec<String>>,
    layer: BTreeMap<String, (Definition, Vec<String>)>,
    source: Source,
    narrow: bool,
) -> Result<(), AgentSpecError> {
    for (name, (mut definition, agent_notes)) in layer {
        if narrow {
            let previous = definitions.get(&name);
            definition.model = previous.and_then(|agent| agent.model.clone());
            if let Some(previous) = previous {
                definition.disabled |= previous.disabled;
                definition.mode = previous.mode.narrow(definition.mode, &name)?;
                definition.steps = match (previous.steps, definition.steps) {
                    (Some(left), Some(right)) => Some(left.min(right)),
                    (Some(limit), None) => Some(limit),
                    (None, limit) => limit,
                };
            }
            if let Some(ceiling) = definitions
                .get(&name)
                .and_then(|agent| agent.tools.as_ref())
            {
                definition.tools = Some(match definition.tools {
                    Some(tools) => tools.intersection(ceiling).cloned().collect(),
                    None => ceiling.clone(),
                });
            }
        }
        if agent_notes.is_empty() {
            notes.remove(&name);
        } else {
            notes.insert(name.clone(), agent_notes);
        }
        sources.insert(name.clone(), source);
        definitions.insert(name, definition);
    }
    Ok(())
}

pub fn composed_agent_ids() -> impl Iterator<Item = &'static str> {
    PRODUCTION_AGENT_IDS
        .iter()
        .chain(TESTKIT_AGENT_IDS)
        .copied()
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Primary,
    Subagent,
    #[default]
    All,
}

impl Mode {
    pub fn permits(self, child: bool) -> bool {
        self == Self::All
            || if child {
                self == Self::Subagent
            } else {
                self == Self::Primary
            }
    }

    pub fn narrow(self, requested: Self, name: &str) -> Result<Self, AgentSpecError> {
        match (self, requested) {
            (Self::All, mode) | (mode, Self::All) => Ok(mode),
            (left, right) if left == right => Ok(left),
            (previous, requested) => Err(AgentSpecError::ModeConflict {
                name: name.to_owned(),
                previous,
                requested,
            }),
        }
    }

    pub fn spell(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Subagent => "subagent",
            Self::All => "all",
        }
    }
}

/// The provider/model shape every admitted model reference shares.
pub(super) fn provider_model(model: &str) -> Option<(String, String)> {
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
pub struct Definition {
    pub name: String,
    pub description: String,
    pub developer_instructions: String,
    pub model: Option<String>,
    pub tools: Option<BTreeSet<String>>,
    pub color: Option<String>,
    pub mode: Mode,
    pub steps: Option<std::num::NonZeroU32>,
    pub disabled: bool,
    pub hidden: bool,
}

impl Definition {
    pub fn validate(&self) -> Result<(), AgentSpecError> {
        if !valid_name(&self.name) || composed_agent_ids().any(|id| id == self.name) {
            return Err(AgentSpecError::Validation(
                "agent name must use a bounded role name or plugin:role and must not replace a composed identity",
            ));
        }
        if self.description.trim().is_empty() || self.description.len() > 1024 {
            return Err(AgentSpecError::Validation(
                "agent description must contain text and fit within 1024 bytes",
            ));
        }
        if self.developer_instructions.trim().is_empty()
            || self.developer_instructions.len() > 48 * 1024
        {
            return Err(AgentSpecError::Validation(
                "agent developer_instructions must contain text and fit within 48 KiB",
            ));
        }
        let _ = self.model()?;
        if self.color.as_deref().is_some_and(|color| {
            ![
                "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
            ]
            .contains(&color)
        }) {
            return Err(AgentSpecError::Validation(
                "agent color must name a supported display color",
            ));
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
                return Err(AgentSpecError::Validation(
                    "agent tools must be at most 256 exact tool names",
                ));
            }
        }
        Ok(())
    }

    pub fn model(&self) -> Result<Option<Value>, AgentSpecError> {
        self.model
            .as_deref()
            .map(|model| {
                let (provider, id) = provider_model(model).ok_or(AgentSpecError::Validation(
                    "agent model must be provider/model",
                ))?;
                Ok(json!({"providerID":provider,"id":id}))
            })
            .transpose()
    }
}

pub fn valid_name(name: &str) -> bool {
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

pub(super) fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}
