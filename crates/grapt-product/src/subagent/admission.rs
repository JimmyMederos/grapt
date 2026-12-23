//! Child Session creation and mode selection through the existing domain service.

use grapt_runtime::SessionPorts;
use grapt_session::subagent::{service as subagent_service, SubagentAdmission, SubagentMode};
use grapt_session::{ForkTurns, SessionSeed};
use grapt_types::{
    AgentId, ClockAuthority, DeterministicAuthorities, EffectiveGraphId, IdAuthority, OperationId,
    SessionId, SubagentOperationId, ToolCallId,
};

use super::{child_routing, AdmittedChild, ChildRouting, ServerApplication};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ChildAdmissionError {
    #[error("child options already have a prepared worktree")]
    WorktreeAlreadyPrepared,
    #[error("{0}")]
    Placement(#[from] super::placement::PlacementError),
    #[error("the history source must be this child admission's tool call")]
    HistorySourceMismatch,
    #[error("{0:?}")]
    ParentLookup(grapt_api::wire::SessionLookupApplicationError),
    #[error("{0}")]
    PermissionPolicy(#[source] crate::permission_preset::EffectivePolicyError),
    #[error("{0}")]
    AgentDefinition(String),
    #[error("{0}")]
    ModelSelection(String),
    #[error("the Subagent model selection is unreadable: {0}")]
    ReadModelSelection(#[source] grapt_session::SessionStoreError),
    #[error("the selected Subagent model cannot run this child: {0}")]
    ExplicitModelSelection(String),
    #[error("the child model target cannot be resolved: {0}")]
    ResolveModelTarget(#[source] crate::execution_port::ExecutionPortError),
    #[error("{0}")]
    Seed(#[from] grapt_session::create::SessionCreateError),
    #[error("{0}")]
    Create(#[from] grapt_runtime::SessionPortError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Store(#[from] subagent_service::SubagentError),
    #[error("the child permission ceiling could not be selected: {0}")]
    PermissionCeiling(#[source] grapt_session::selection::SelectionError),
    #[error("the child's history could not be forked: {0}")]
    ForkHistory(#[source] grapt_session::lifecycle::SessionLifecycleError),
    #[error("the child agent could not be selected: {0}")]
    SelectAgent(#[source] grapt_session::selection::SelectionError),
    #[error("the child task could not be named: {0}")]
    NameChild(#[source] grapt_session::title::TitleError),
    #[error("the child model could not be selected: {0}")]
    SelectModel(#[source] grapt_session::selection::SelectionError),
    #[error("minted operation id is invalid")]
    OperationId,
    #[error("minted subagent id is invalid")]
    SubagentId,
    #[error("minted effective graph id is invalid")]
    EffectiveGraphId,
}

impl From<ChildAdmissionError> for String {
    fn from(error: ChildAdmissionError) -> Self {
        error.to_string()
    }
}

/// Options for the shared admission seam. Placement defaults to the parent.
#[derive(Debug)]
pub(crate) struct ChildOptions {
    mode: SubagentMode,
    history_before_call: Option<(ToolCallId, ForkTurns)>,
    worktree: Option<super::placement::PreparedWorktree>,
}

impl ChildOptions {
    pub(crate) const fn new(mode: SubagentMode) -> Self {
        Self {
            mode,
            worktree: None,
            history_before_call: None,
        }
    }

    pub(crate) fn with_history_before(mut self, call: ToolCallId, turns: ForkTurns) -> Self {
        self.history_before_call = Some((call, turns));
        self
    }

    pub(crate) async fn with_worktree(
        mut self,
        application: &ServerApplication,
        parent: &SessionId,
    ) -> Result<Self, ChildAdmissionError> {
        if self.worktree.is_some() {
            return Err(ChildAdmissionError::WorktreeAlreadyPrepared);
        }
        self.worktree =
            Some(super::placement::PreparedWorktree::prepare(application, parent).await?);
        Ok(self)
    }

    /// The prepared checkout's source and root, when there is one.
    pub(super) fn worktree_removal(&self) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        self.worktree
            .as_ref()
            .map(super::placement::PreparedWorktree::removal)
    }

    fn directory<'a>(
        &'a self,
        parent: &SessionId,
        source: &'a str,
    ) -> Result<&'a str, ChildAdmissionError> {
        match &self.worktree {
            Some(worktree) => worktree
                .directory(parent, source)
                .map_err(ChildAdmissionError::Placement),
            None => Ok(source),
        }
    }
}

/// Create the child before recording an operation that refers to it.
/// A later admission failure leaves an inert, visible Session for inspection.
pub(crate) fn admit_with_options(
    application: &ServerApplication,
    parent: &SessionId,
    agent: &AgentId,
    description: &str,
    tool_call: Option<ToolCallId>,
    options: &ChildOptions,
) -> Result<AdmittedChild, ChildAdmissionError> {
    if options
        .history_before_call
        .as_ref()
        .is_some_and(|(source, _)| tool_call.as_ref() != Some(source))
    {
        return Err(ChildAdmissionError::HistorySourceMismatch);
    }
    let record = application
        .control_record(parent)
        .map_err(ChildAdmissionError::ParentLookup)?;
    // Placement was prepared before admission. Refuse a mismatched parent or
    // source before any child Session or operation can be written.
    let directory = options.directory(parent, record.placement.directory())?;
    let service_root = application.plugins.service_root();
    let parent_policy = crate::agent_definitions::effective_policy(service_root, &record, |id| {
        crate::application::context::ancestor_record(application, id)
            .map_err(crate::permission_preset::EffectivePolicyError::AncestorLookup)
    })
    .map_err(ChildAdmissionError::PermissionPolicy)?;
    let routing = admission_routing(
        application,
        parent,
        agent,
        &record,
        directory,
        service_root,
        options.history_before_call.is_some(),
    )?;
    let seed = SessionSeed::new(record.project.clone(), directory.to_owned(), description)?
        .with_parent(parent.clone())
        .with_agent(agent.as_str())?;

    let fork = options
        .history_before_call
        .as_ref()
        .map(|(call, turns)| {
            let placement = if options.worktree.is_some() {
                seed.placement()?
            } else {
                record.placement
            };
            Ok::<_, ChildAdmissionError>((call.clone(), *turns, placement))
        })
        .transpose()?;
    let app = application.clone();
    let parent = parent.clone();
    let agent = agent.clone();
    let description = description.to_owned();
    let preset = parent_policy.preset.name();
    let mode = options.mode;
    application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            verify_recovered_before_commit(&app, routing.recovered_sign_in.as_ref())?;
            let authorities = DeterministicAuthorities::new(&*app.clock, &*app.ids);
            let session = create_child_session(
                inbox,
                &authorities,
                &parent,
                &agent,
                &description,
                &seed,
                fork,
            )?;
            grapt_session::selection::select_preset_committed(
                inbox.store_mut(),
                &authorities,
                &session,
                Some(preset),
                &mut [&mut grapt_session::SessionListProjector],
            )
            .map_err(ChildAdmissionError::PermissionCeiling)?;
            bind_recovered_child_sign_in(&app, &session, &routing)?;
            let model_seq = select_child_model(inbox, &authorities, &session, routing.selection)?;
            if let Some(seq) = model_seq {
                crate::application::input_events::publish(inbox, &app.hub, &session, seq);
            }
            let (operation, subagent, effective_graph) = mint_admission_ids(&app)?;
            let admission = SubagentAdmission {
                operation,
                subagent: subagent.clone(),
                child: session.clone(),
                parent,
                agent,
                model: routing.target,
                description,
                mode,
                tool_call,
                effective_graph,
            };
            subagent_service::ensure_schema_on(inbox.store())?;
            subagent_service::open_on(inbox.store(), &admission, app.clock.now().as_millis())?;
            Ok(AdmittedChild {
                session,
                operation: subagent,
                recovered_sign_in: routing.recovered_sign_in,
            })
        })?
}

fn admission_routing(
    application: &ServerApplication,
    parent: &SessionId,
    agent: &AgentId,
    record: &grapt_session::SessionRecord,
    directory: &str,
    service_root: &std::path::Path,
    forks_history: bool,
) -> Result<ChildRouting, ChildAdmissionError> {
    let agents =
        crate::agent_definitions::Catalog::read(service_root, std::path::Path::new(directory))
            .map_err(|error| ChildAdmissionError::AgentDefinition(error.to_string()))?;
    let definition_model = agents
        .selected_for(agent.as_str(), true)
        .map_err(|error| ChildAdmissionError::AgentDefinition(error.to_string()))?
        .map(|definition| definition.model())
        .transpose()
        .map_err(|error| ChildAdmissionError::AgentDefinition(error.to_string()))?
        .flatten();
    let parent_agents = crate::agent_definitions::Catalog::read(
        service_root,
        std::path::Path::new(record.placement.directory()),
    )
    .map_err(|error| ChildAdmissionError::AgentDefinition(error.to_string()))?;
    let parent_definition_model = parent_agents
        .selected(record.agent.as_deref().unwrap_or("default"))
        .map_err(|error| ChildAdmissionError::AgentDefinition(error.to_string()))?
        .map(|definition| definition.model())
        .transpose()
        .map_err(|error| ChildAdmissionError::AgentDefinition(error.to_string()))?
        .flatten();
    child_routing(
        application,
        parent,
        record.model.as_ref().or(parent_definition_model.as_ref()),
        definition_model.as_ref(),
        forks_history,
    )
}

fn create_child_session(
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    authorities: &DeterministicAuthorities<'_>,
    parent: &SessionId,
    agent: &AgentId,
    description: &str,
    seed: &SessionSeed,
    fork: Option<(ToolCallId, ForkTurns, grapt_types::LocationRef)>,
) -> Result<SessionId, ChildAdmissionError> {
    let Some((call, turns, placement)) = fork else {
        return SessionPorts::new(inbox, authorities)
            .create(seed)
            .map(|created| created.session)
            .map_err(ChildAdmissionError::Create);
    };
    let forked = grapt_session::fork_session_before_call_at_location(
        inbox.store_mut(),
        authorities,
        parent,
        &call,
        turns,
        &placement,
        &mut [&mut grapt_session::inbox::InboxProjector],
    )
    .map_err(ChildAdmissionError::ForkHistory)?;
    grapt_session::selection::select_agent_committed(
        inbox.store_mut(),
        authorities,
        &forked.session,
        agent,
        &mut [&mut grapt_session::SessionListProjector],
    )
    .map_err(ChildAdmissionError::SelectAgent)?;
    grapt_session::title::rename_session(
        inbox.store_mut(),
        authorities,
        &forked.session,
        description,
    )
    .map_err(ChildAdmissionError::NameChild)?;
    Ok(forked.session)
}

fn select_child_model(
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    selection: Option<serde_json::Value>,
) -> Result<Option<u64>, ChildAdmissionError> {
    let Some(model) = selection else {
        return Ok(None);
    };
    grapt_session::selection::select_model_committed(
        inbox.store_mut(),
        authorities,
        session,
        &model,
        &mut [&mut grapt_session::SessionListProjector],
    )
    .map_err(ChildAdmissionError::SelectModel)
}

fn mint_admission_ids(
    application: &ServerApplication,
) -> Result<(OperationId, SubagentOperationId, EffectiveGraphId), ChildAdmissionError> {
    let operation = OperationId::new(format!("opr_{}", application.ids.mint().as_str()))
        .ok_or(ChildAdmissionError::OperationId)?;
    let subagent = SubagentOperationId::new(format!("sub_{}", application.ids.mint().as_str()))
        .ok_or(ChildAdmissionError::SubagentId)?;
    let effective_graph = EffectiveGraphId::new(format!("efg_{}", application.ids.mint().as_str()))
        .ok_or(ChildAdmissionError::EffectiveGraphId)?;
    Ok((operation, subagent, effective_graph))
}

fn bind_recovered_child_sign_in(
    app: &ServerApplication,
    session: &SessionId,
    routing: &ChildRouting,
) -> Result<(), ChildAdmissionError> {
    let (Some((provider, stamp)), Some(selection)) =
        (routing.recovered_sign_in.clone(), routing.selection.clone())
    else {
        return Ok(());
    };
    if !app.providers.bind_recovered_session(
        session.clone(),
        crate::providers::generation::RecoveredSessionGuard {
            provider,
            stamp,
            selection,
        },
    ) {
        return Err(ChildAdmissionError::ModelSelection(
            "the connection sign-in guard is unavailable; choose a model with /model".into(),
        ));
    }
    Ok(())
}

fn verify_recovered_before_commit(
    app: &ServerApplication,
    guard: Option<&super::RecoveredSignIn>,
) -> Result<(), ChildAdmissionError> {
    if !super::verify_recovered_sign_in(app, guard) {
        return Err(ChildAdmissionError::ModelSelection(
            "the connection sign-in changed before child admission; choose a model with /model"
                .into(),
        ));
    }
    Ok(())
}
