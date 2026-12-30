//! Effective instruction inputs for the ordinary provider plan.
//! Override-first file selection.
// Copyright 2025 OpenAI. Modified by Grapt for bounded ambient and scoped discovery.

use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(test)]
pub(crate) mod source {
    pub(crate) use grapt_extensions::instructions::testkit::source as testing;
}
#[cfg(test)]
use grapt_extensions::instructions::testkit::{
    builtin_epoch, read_instruction_file, MAX_FILES, MAX_FILE_BYTES,
};
#[cfg(not(test))]
use grapt_extensions::instructions::tool_epoch;
#[cfg(test)]
mod tool_epoch {
    pub(super) use grapt_extensions::instructions::testkit::tool_epoch::FROZEN;
    pub(super) use grapt_extensions::instructions::tool_epoch::{Catalog, STATEENGINE};
}
use grapt_extensions::instructions::{
    ambient_observation, bounded_reason, epoch, key, render_skills, AmbientObservation,
    StateEngine, MAX_INSTRUCTION_BYTES, SURFACE,
};
pub(crate) use grapt_extensions::instructions::{
    scoped_for_read, warn_skipped, BuiltinEpoch, LensChoice, LensEpoch, PrefixLayout, PrefixShape,
    INSTRUCTION_FILES, SCOPED_PRECEDENCE,
};
pub(super) use grapt_extensions::instructions::{PreparedInstructions, RefreshError};
use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox, InboxGateway};
use grapt_session::instruction::{
    InstructionService, InstructionValue, RefreshInput, SourceObservation,
};
use grapt_types::{ClockAuthority, EventId, IdAuthority, InstructionKey, SessionId};

use crate::catalogs::CatalogHost;
use refresh::InstructionRefresh;

mod refresh;

#[derive(Debug, thiserror::Error)]
pub(crate) enum InstructionRootsError {
    #[error("{0}")]
    Environment(#[from] grapt_extensions::CatalogError),
    #[error("{0}")]
    AgentCatalog(#[from] crate::agent_definitions::AgentCatalogError),
    #[error("{0}")]
    AgentSelection(#[from] crate::agent_definitions::AgentSelectionRefusal),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InstructionSnapshotError {
    #[error("{0}")]
    Store(#[from] grapt_session::instruction::InstructionError),
    #[error("Complete a response in this Session before using /side.")]
    MissingHistory,
    #[error("{0}")]
    Prepare(#[from] grapt_extensions::instructions::InstructionsError),
}

#[derive(Debug, Clone)]
enum SkillsLoad {
    Loaded(Vec<crate::catalogs::SkillSummary>),
    Unavailable(String),
}

#[derive(Debug, Clone)]
pub(super) struct InstructionRoots {
    directory: PathBuf,
    project: PathBuf,
    config: PathBuf,
    /// The skills offered for this prompt, read once at the async boundary
    /// before planning. A catalog that cannot be read is carried as its
    /// reason, so guidance becomes Unavailable rather than silently empty.
    skills: SkillsLoad,
    skill_warnings: Vec<String>,
    agents: String,
    project_memory: ProjectMemoryLoad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProjectMemoryLoad {
    Loaded(Option<String>),
    Unavailable(String),
}

impl InstructionRoots {
    /// The roots for a turn at `location`, which the Session resolved once
    /// and reuses (SC-REL-11): no turn spawns Git to find them.
    #[cfg(test)]
    pub(super) async fn discover(
        location: &crate::locations::ResolvedLocation,
        plugins: &impl CatalogHost,
        agent: &str,
    ) -> Result<Self, InstructionRootsError> {
        Self::discover_inner(location, plugins, agent, None).await
    }

    pub(super) async fn discover_for_session(
        location: &crate::locations::ResolvedLocation,
        plugins: &impl CatalogHost,
        agent: &str,
        gateway: &InboxGateway,
        session: &SessionId,
    ) -> Result<Self, InstructionRootsError> {
        Self::discover_inner(location, plugins, agent, Some((gateway, session))).await
    }

    async fn discover_inner(
        location: &crate::locations::ResolvedLocation,
        plugins: &impl CatalogHost,
        agent: &str,
        recorded: Option<(&InboxGateway, &SessionId)>,
    ) -> Result<Self, InstructionRootsError> {
        let environment = grapt_extensions::CatalogEnvironment::read(plugins.service_root())?;
        let directory = PathBuf::from(&location.directory);
        let (skills, skill_warnings) =
            match crate::catalogs::current_skills_typed(plugins, &directory).await {
                Ok(catalog) => (
                    SkillsLoad::Loaded(crate::catalogs::offered(&catalog.entries)),
                    catalog.warnings,
                ),
                Err(error) => (
                    SkillsLoad::Unavailable(bounded_reason(&error.to_string())),
                    Vec::new(),
                ),
            };
        let agents = crate::agent_definitions::Catalog::read(plugins.service_root(), &directory)?
            .guidance(agent)?;
        let skip_memory = match recorded {
            Some((gateway, session)) => project_memory_recorded(gateway, session).await,
            None => false,
        };
        let project_memory = if skip_memory {
            ProjectMemoryLoad::Loaded(None)
        } else {
            load_project_memory(plugins, &directory).await
        };
        Ok(Self {
            directory,
            project: PathBuf::from(&location.project_directory),
            agents,
            config: environment.config,
            skills,
            skill_warnings,
            project_memory,
        })
    }

    /// `core/skill-guidance`: skill metadata only, so the model can choose one
    /// to load without every skill's content entering every request.
    fn skill_guidance(
        &self,
    ) -> Result<
        (SourceObservation, Option<String>),
        grapt_extensions::instructions::InstructionsError,
    > {
        let key = key("core/skill-guidance")?;
        Ok(match &self.skills {
            SkillsLoad::Loaded(skills) if skills.is_empty() => {
                (SourceObservation::Removed { key }, self.skill_warning())
            }
            SkillsLoad::Loaded(skills) => (
                SourceObservation::Available {
                    key,
                    value: InstructionValue::Text(render_skills(skills)),
                },
                self.skill_warning(),
            ),
            SkillsLoad::Unavailable(reason) => (
                SourceObservation::Unavailable { key },
                Some(format!(
                    "Instruction source core/skill-guidance is temporarily unavailable: {reason}. Continuing with its last known value."
                )),
            ),
        })
    }

    fn skill_warning(&self) -> Option<String> {
        if self.skill_warnings.is_empty() {
            return None;
        }
        let mut warning = String::new();
        for line in &self.skill_warnings {
            if warning.len().saturating_add(line.len()) > 8192 {
                warning.push_str("[additional skill warnings truncated]");
                break;
            }
            if !warning.is_empty() {
                warning.push('\n');
            }
            warning.push_str(line);
        }
        Some(warning)
    }

    fn ambient(
        &self,
    ) -> Result<AmbientObservation, grapt_extensions::instructions::InstructionsError> {
        ambient_observation(&self.config, &self.directory, &self.project)
    }
}

pub(super) struct RequestGuidance<'a> {
    pub mcp: &'a str,
    pub stateengine: StateEngine,
    pub sandboxed_shell: bool,
}

pub(super) struct EffectiveInstructions {
    pub(super) roots: InstructionRoots,
    pub(super) gateway: InboxGateway,
    pub(super) session: SessionId,
    pub(super) ids: Arc<dyn IdAuthority + Send + Sync>,
    pub(super) clock: Arc<dyn ClockAuthority + Send + Sync>,
    /// Whether a user follows this Session in a window, not a headless run.
    pub(super) interactive: bool,
}

impl EffectiveInstructions {
    #[cfg(test)]
    pub(super) fn refresh(&self) -> Result<PreparedInstructions, RefreshError> {
        self.refresh_with_tools(None)
    }

    #[cfg(test)]
    pub(super) fn refresh_with_tools(
        &self,
        tools: Option<(&[grapt_provider::ToolDefinition], bool)>,
    ) -> Result<PreparedInstructions, RefreshError> {
        let lens = LensChoice {
            pin: grapt_types::tool_lens::LensPin::canonical_current(
                grapt_types::tool_lens::HostShell::current_default(),
            ),
            family: grapt_types::tool_lens::ModelToolFamily::Unknown,
            auto: true,
        };
        self.refresh_with_catalog(tools, None, lens)
    }

    pub(super) fn refresh_with_catalog(
        &self,
        tools: Option<(&[grapt_provider::ToolDefinition], bool)>,
        guidance: Option<RequestGuidance<'_>>,
        lens: LensChoice,
    ) -> Result<PreparedInstructions, RefreshError> {
        // File I/O precedes the synchronous Session-owned journal transaction.
        let (ambient, workspace, (skill_guidance, skill_notice)) =
            crate::application::read_projection::blocking(|| {
                let ambient = self.roots.ambient()?;
                let workspace = ambient.workspace(
                    &self.roots.directory,
                    guidance.as_ref().is_some_and(|g| g.sandboxed_shell),
                );
                Ok::<_, RefreshError>((ambient, workspace, self.roots.skill_guidance()?))
            })?;
        let ambient_notice = ambient.notice();
        let mut catalog = None;
        let mut stateengine = StateEngine::default();
        let mut mcp_guidance = None;
        if let Some((tools, failed)) = tools {
            if let Some(RequestGuidance {
                mcp: guidance,
                stateengine: offered,
                ..
            }) = guidance
            {
                stateengine = offered;
                // Only currently authorized live routes can contribute guidance.
                let key = key("core/mcp-guidance")?;
                mcp_guidance = Some(if guidance.is_empty() {
                    SourceObservation::Removed { key }
                } else {
                    SourceObservation::Available {
                        key,
                        value: InstructionValue::Text(guidance.to_owned()),
                    }
                });
            }
            catalog = Some(tool_epoch::Catalog::new(tools, failed, &stateengine)?);
        }
        // Only the Session ID differs between two fresh Sessions of one
        // project. It is its own source, session/id, which both layouts put
        // last, so everything before it is a prefix the provider can reuse
        // across Sessions; nothing reads it from here.
        let environment = format!(
            "Working directory: {}\nWorkspace root: {}\nPlatform: {}",
            self.roots.directory.display(),
            self.roots.project.display(),
            std::env::consts::OS
        );
        let refresh = InstructionRefresh {
            ids: self.ids.clone(),
            clock: self.clock.clone(),
            session: self.session.clone(),
            ambient: ambient.source,
            workspace,
            skill_guidance,
            project_memory: self.roots.project_memory.clone(),
            notices: [ambient_notice, skill_notice],
            catalog,
            stateengine,
            mcp_guidance,
            environment,
            agents: self.roots.agents.clone(),
            lens,
            interactive: self.interactive,
        };
        // The gateway's blocking wait already hands a multi-thread worker's
        // other tasks to another thread before it parks.
        self.gateway
            .exclusive_blocking(move |inbox| refresh.record(inbox.store_mut()))
            .map_err(|error| error.to_string())?
    }
}

/// Copy the effective instruction epoch without refreshing its durable journal.
pub(crate) fn snapshot<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    shape: PrefixShape,
) -> Result<Vec<CodexInputItem>, InstructionSnapshotError> {
    let history = InstructionService::request_history(inbox.store(), session)?
        .ok_or(InstructionSnapshotError::MissingHistory)?;
    warn_skipped(&history.skipped);
    let prepared = epoch::prepare(history, [None, None, None], &[])?;
    Ok(prepared.prefix(false, shape))
}

/// Whether `core/project-memory` has already been established for `session`
/// (`Present` or `Absent`), so later turns skip re-reading `MEMORY.md`.
async fn project_memory_recorded(gateway: &InboxGateway, session: &SessionId) -> bool {
    let Ok(memory_key) = key("core/project-memory") else {
        return false;
    };
    let gateway = gateway.clone();
    let session = session.clone();
    tokio::task::spawn_blocking(move || {
        gateway
            .exclusive_blocking(move |inbox| {
                InstructionService::recorded_value(inbox.store(), &session, &memory_key)
            })
            .ok()
            .and_then(Result::ok)
            .is_some_and(|recorded| {
                matches!(
                    recorded,
                    grapt_session::instruction::RecordedValue::Present(_)
                        | grapt_session::instruction::RecordedValue::Absent
                )
            })
    })
    .await
    .unwrap_or(false)
}

async fn load_project_memory(
    plugins: &impl CatalogHost,
    workspace_root: &Path,
) -> ProjectMemoryLoad {
    if plugins.is_ephemeral_runtime() || plugins.service_root().as_os_str().is_empty() {
        return ProjectMemoryLoad::Loaded(None);
    }
    let service_root = plugins.service_root().to_path_buf();
    let workspace_root = workspace_root.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        grapt_service::memory::MemoryStore::open(&service_root, &workspace_root)
            .and_then(|store| store.read_index_framed())
            .map_err(|error| bounded_reason(&error.to_string()))
    })
    .await;
    match result {
        Ok(Ok(memory)) => ProjectMemoryLoad::Loaded(memory),
        Ok(Err(reason)) => ProjectMemoryLoad::Unavailable(reason),
        Err(error) => ProjectMemoryLoad::Unavailable(bounded_reason(&error.to_string())),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sustained_tests;
