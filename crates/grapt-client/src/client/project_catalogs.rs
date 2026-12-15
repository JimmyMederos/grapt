//! Project gateway rows, active location/launch scope, and agent/model rosters.

use super::effort;
use crate::wire::{
    AgentRow, AgentWireId, ModelRow, ModelVariantWireId, ModelWireId, ProjectRow, ProviderWireId,
};

/// Project, agent, model, and launch selection state for [`super::Client`].
#[derive(Debug, Default)]
pub(super) struct ProjectCatalogs {
    projects: Vec<ProjectRow>,
    project: Option<ProjectRow>,
    launch_project: Option<ProjectRow>,
    launch_directory: Option<String>,
    agents: Vec<AgentRow>,
    agent: Option<AgentWireId>,
    models: Vec<ModelRow>,
    model: Option<ModelRow>,
    default_model: Option<ModelRow>,
    /// The subagent model for the selected session, once read. The outer
    /// `Option` is "read at all"; the inner one is the contract's NULL.
    pub(super) subagent_model: Option<Option<ModelRow>>,
    launch_effort: Option<effort::LaunchEffort>,
}

impl ProjectCatalogs {
    pub(super) fn projects(&self) -> &[ProjectRow] {
        &self.projects
    }

    pub(super) fn set_projects(&mut self, projects: Vec<ProjectRow>) {
        self.projects = projects;
    }

    /// Place the explicitly offered launch project at the front of `rows`.
    pub(super) fn prepend_launch_project(&self, rows: &mut Vec<ProjectRow>) {
        if let Some(project) = &self.launch_project {
            rows.retain(|row| row.id != project.id || row.worktree != project.worktree);
            rows.insert(0, project.clone());
        }
    }

    pub(super) fn project(&self) -> Option<&ProjectRow> {
        self.project.as_ref()
    }

    /// Selected project's worktree directory, if a project is active.
    pub(super) fn project_directory(&self) -> Option<&str> {
        self.project.as_ref().map(|row| row.worktree.as_str())
    }

    pub(super) fn project_matches(&self, project: &ProjectRow) -> bool {
        self.project.as_ref() == Some(project)
    }

    pub(super) fn launch_project(&self) -> Option<&ProjectRow> {
        self.launch_project.as_ref()
    }

    /// Whether an explicit launch project was offered and matches `project`.
    pub(super) fn launch_project_matches(&self, project: &ProjectRow) -> bool {
        self.launch_project
            .as_ref()
            .is_some_and(|offered| offered.id == project.id && offered.worktree == project.worktree)
    }

    /// Whether an explicit launch project was offered and disagrees with `project`.
    pub(super) fn launch_project_conflicts(&self, project: &ProjectRow) -> bool {
        self.launch_project
            .as_ref()
            .is_some_and(|offered| offered.id != project.id || offered.worktree != project.worktree)
    }

    /// Directory for creating a new session: the explicit launch directory when
    /// it belongs to the active project, otherwise the project's own worktree.
    pub(super) fn creation_directory(&self) -> Option<&str> {
        let project = self.project.as_ref()?;
        Some(
            self.launch_directory
                .as_deref()
                .filter(|_| self.launch_project.as_ref() == Some(project))
                .unwrap_or(&project.worktree),
        )
    }

    /// Record the validated launch directory and its resolved project.
    pub(super) fn set_launch_offer(&mut self, directory: String, project: ProjectRow) {
        self.launch_directory = Some(directory);
        self.launch_project = Some(project);
    }

    /// Switch the active project, clearing agent and model choices that belong
    /// to the previous location.
    pub(super) fn select_project(&mut self, project: ProjectRow) {
        self.project = Some(project);
        self.agent = None;
        self.model = None;
    }

    /// Install a validated worktree attachment's project, agent, enabled model,
    /// and subagent model while clearing any launch-directory offer.
    pub(super) fn install_attachment_selection(
        &mut self,
        project: ProjectRow,
        agent: Option<AgentWireId>,
        model: Option<ModelRow>,
        subagents: Option<ModelRow>,
    ) {
        self.project = Some(project);
        self.launch_project = None;
        self.agent = agent;
        self.model = model.and_then(|selected| self.find_enabled_model(&selected));
        self.subagent_model = Some(subagents);
    }

    /// Detach the active project, agent, and model choices together.
    pub(super) fn clear_selection(&mut self) {
        self.agent = None;
        self.model = None;
        self.project = None;
    }

    /// Clear cached agent, model, and default-model rosters before a refresh.
    pub(super) fn clear_rosters(&mut self) {
        self.agents.clear();
        self.models.clear();
        self.default_model = None;
    }

    pub(super) fn agents(&self) -> &[AgentRow] {
        &self.agents
    }

    pub(super) fn set_agents(&mut self, agents: Vec<AgentRow>) {
        self.agents = agents;
    }

    pub(super) fn agent(&self) -> Option<&AgentWireId> {
        self.agent.as_ref()
    }

    pub(super) fn set_agent(&mut self, agent: Option<AgentWireId>) {
        self.agent = agent;
    }

    pub(super) fn offers_agent(&self, id: &AgentWireId) -> bool {
        self.agents.iter().any(|row| &row.id == id)
    }

    pub(super) fn preferred_default_agent(&self) -> Option<AgentWireId> {
        self.agents
            .iter()
            .find(|row| row.name.eq_ignore_ascii_case("default"))
            .or_else(|| self.agents.first())
            .map(|row| row.id.clone())
    }

    pub(super) fn models(&self) -> &[ModelRow] {
        &self.models
    }

    pub(super) fn set_models(&mut self, models: Vec<ModelRow>) {
        self.models = models;
    }

    pub(super) fn model(&self) -> Option<&ModelRow> {
        self.model.as_ref()
    }

    /// Record an explicit model choice and consume any pending launch effort.
    pub(super) fn select_model(&mut self, model: ModelRow) {
        self.model = Some(model);
        self.launch_effort = None;
    }

    pub(super) fn clear_model(&mut self) {
        self.model = None;
    }

    pub(super) fn restore_model(&mut self, model: Option<ModelRow>) {
        self.model = model;
    }

    /// Restore `model` only if it is currently offered and enabled.
    pub(super) fn restore_enabled_model(&mut self, model: Option<ModelRow>) {
        self.model = model.and_then(|selected| self.find_enabled_model(&selected));
    }

    /// Adopt a session's model from the catalog when present, falling back to
    /// the raw session row or the location's default model.
    pub(super) fn adopt_session_model(&mut self, selected: Option<ModelRow>) {
        self.model = selected
            .map(|model| {
                self.models
                    .iter()
                    .find(|row| same_model(row, &model))
                    .cloned()
                    .unwrap_or(model)
            })
            .or_else(|| self.default_model.clone());
    }

    pub(super) fn offers_model(&self, model: &ModelRow) -> bool {
        self.models.iter().any(|row| same_model(row, model))
    }

    /// Find an enabled model matching `(id, provider_id, variant)`.
    pub(super) fn find_enabled_model(&self, selected: &ModelRow) -> Option<ModelRow> {
        self.models
            .iter()
            .find(|row| same_model(row, selected) && row.enabled)
            .cloned()
    }

    /// Find an enabled model matching explicit `(id, provider_id, variant)` parts.
    pub(super) fn find_enabled_model_by_parts(
        &self,
        id: &ModelWireId,
        provider_id: &ProviderWireId,
        variant: Option<&ModelVariantWireId>,
    ) -> Option<ModelRow> {
        self.models
            .iter()
            .find(|row| {
                row.enabled
                    && &row.id == id
                    && &row.provider_id == provider_id
                    && row.variant.as_ref() == variant
            })
            .cloned()
    }

    /// Find the catalog variant row matching `model` with explicit `variant`.
    pub(super) fn find_model_variant(
        &self,
        model: &ModelRow,
        variant: &ModelVariantWireId,
    ) -> Option<ModelRow> {
        self.models
            .iter()
            .find(|row| {
                row.id == model.id
                    && row.provider_id == model.provider_id
                    && row.variant.as_ref() == Some(variant)
            })
            .cloned()
    }

    pub(super) fn first_enabled_model(&self) -> Option<ModelRow> {
        self.models.iter().find(|row| row.enabled).cloned()
    }

    pub(super) fn default_model(&self) -> Option<&ModelRow> {
        self.default_model.as_ref()
    }

    pub(super) fn set_default_model(&mut self, default: Option<ModelRow>) {
        self.default_model = default;
    }

    pub(super) fn set_subagent_model(&mut self, model: Option<ModelRow>) {
        self.subagent_model = Some(model);
    }

    /// Clear the per-session subagent model cache when the active session changes.
    pub(super) fn clear_subagent_model(&mut self) {
        self.subagent_model = None;
    }

    /// Whether project, agent, and model selections are all populated.
    pub(super) fn ready_to_chat(&self) -> bool {
        self.project.is_some() && self.agent.is_some() && self.model.is_some()
    }

    pub(super) fn launch_effort(&self) -> Option<&effort::LaunchEffort> {
        self.launch_effort.as_ref()
    }

    pub(super) fn has_launch_effort(&self) -> bool {
        self.launch_effort.is_some()
    }

    pub(super) fn set_launch_effort(&mut self, effort: Option<effort::LaunchEffort>) {
        self.launch_effort = effort;
    }

    pub(super) fn take_launch_effort(&mut self) -> Option<effort::LaunchEffort> {
        self.launch_effort.take()
    }
}

fn same_model(a: &ModelRow, b: &ModelRow) -> bool {
    a.id == b.id && a.provider_id == b.provider_id && a.variant == b.variant
}
