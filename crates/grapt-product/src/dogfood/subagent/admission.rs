//! Child Session creation and mode selection through the existing domain service.

use grapt_runtime::SessionPorts;
use grapt_session::subagent::{service as subagent_service, SubagentAdmission, SubagentMode};
use grapt_session::SessionSeed;
use grapt_types::{
    AgentId, ClockAuthority, DeterministicAuthorities, EffectiveGraphId, IdAuthority, OperationId,
    SessionId, SubagentOperationId, ToolCallId,
};

use super::{child_routing, AdmittedChild, ChildRouting, ServerApplication};

/// Options for the shared admission seam. Placement defaults to the parent.
#[derive(Debug)]
pub(in crate::dogfood) struct ChildOptions {
    mode: SubagentMode,
    history_before_call: Option<ToolCallId>,
    worktree: Option<super::placement::PreparedWorktree>,
}

impl ChildOptions {
    pub(in crate::dogfood) const fn new(mode: SubagentMode) -> Self {
        Self {
            mode,
            worktree: None,
            history_before_call: None,
        }
    }

    pub(in crate::dogfood) fn with_history_before(mut self, call: ToolCallId) -> Self {
        self.history_before_call = Some(call);
        self
    }

    pub(in crate::dogfood) async fn with_worktree(
        mut self,
        application: &ServerApplication,
        parent: &SessionId,
    ) -> Result<Self, String> {
        if self.worktree.is_some() {
            return Err("child options already have a prepared worktree".into());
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

    fn directory<'a>(&'a self, parent: &SessionId, source: &'a str) -> Result<&'a str, String> {
        match &self.worktree {
            Some(worktree) => worktree.directory(parent, source),
            None => Ok(source),
        }
    }
}

/// Create the child before recording an operation that refers to it.
/// A later admission failure leaves an inert, visible Session for inspection.
pub(in crate::dogfood) fn admit_with_options(
    application: &ServerApplication,
    parent: &SessionId,
    agent: &AgentId,
    description: &str,
    tool_call: Option<ToolCallId>,
    options: &ChildOptions,
) -> Result<AdmittedChild, String> {
    if options
        .history_before_call
        .as_ref()
        .is_some_and(|source| tool_call.as_ref() != Some(source))
    {
        return Err("the history source must be this child admission's tool call".into());
    }
    let record = application
        .control_record(parent)
        .map_err(|error| format!("{error:?}"))?;
    // Placement was prepared before admission. Refuse a mismatched parent or
    // source before any child Session or operation can be written.
    let directory = options.directory(parent, record.placement.directory())?;
    let provider_catalog = application.catalog_snapshot();
    let service_root = std::path::Path::new(&provider_catalog.directory);
    let parent_policy = crate::dogfood::permission_preset::effective(service_root, &record, |id| {
        application
            .control_record(id)
            .map_err(crate::dogfood::permission_preset::EffectivePolicyError::AncestorLookup)
    })
    .map_err(|error| error.to_string())?;
    let routing = admission_routing(application, parent, agent, &record, directory, service_root)?;
    let seed = SessionSeed::new(record.project.clone(), directory.to_owned(), description)
        .map_err(|error| error.to_string())?
        .with_parent(parent.clone())
        .with_agent(agent.as_str())
        .map_err(|error| error.to_string())?;

    let fork = options
        .history_before_call
        .as_ref()
        .map(|call| {
            let placement = if options.worktree.is_some() {
                seed.placement().map_err(|error| error.to_string())?
            } else {
                record.placement
            };
            Ok::<_, String>((call.clone(), placement))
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
            .map_err(|error| {
                format!("the child permission ceiling could not be selected: {error}")
            })?;
            let model_seq = select_child_model(inbox, &authorities, &session, routing.selection)?;
            if let Some(seq) = model_seq {
                crate::dogfood::input_events::publish(inbox, &app.hub, &session, seq);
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
            subagent_service::ensure_schema_on(inbox.store()).map_err(|error| error.to_string())?;
            subagent_service::open_on(inbox.store(), &admission, app.clock.now().as_millis())
                .map_err(|error| error.to_string())?;
            Ok(AdmittedChild {
                session,
                operation: subagent,
            })
        })
        .map_err(|error| error.to_string())?
}

fn admission_routing(
    application: &ServerApplication,
    parent: &SessionId,
    agent: &AgentId,
    record: &grapt_session::SessionRecord,
    directory: &str,
    service_root: &std::path::Path,
) -> Result<ChildRouting, String> {
    let agents = crate::dogfood::agent_definitions::Catalog::read(
        service_root,
        std::path::Path::new(directory),
    )?;
    let definition_model = agents
        .selected_for(agent.as_str(), true)?
        .map(|definition| definition.model())
        .transpose()?
        .flatten();
    let parent_agents = crate::dogfood::agent_definitions::Catalog::read(
        service_root,
        std::path::Path::new(record.placement.directory()),
    )?;
    let parent_definition_model = parent_agents
        .selected(record.agent.as_deref().unwrap_or("default"))?
        .map(|definition| definition.model())
        .transpose()?
        .flatten();
    child_routing(
        application,
        parent,
        record.model.as_ref().or(parent_definition_model.as_ref()),
        definition_model.as_ref(),
    )
}

fn create_child_session(
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    authorities: &DeterministicAuthorities<'_>,
    parent: &SessionId,
    agent: &AgentId,
    description: &str,
    seed: &SessionSeed,
    fork: Option<(ToolCallId, grapt_types::LocationRef)>,
) -> Result<SessionId, String> {
    let Some((call, placement)) = fork else {
        return SessionPorts::new(inbox, authorities)
            .create(seed)
            .map(|created| created.session)
            .map_err(|error| error.to_string());
    };
    let forked = grapt_session::fork_session_before_call_at_location(
        inbox.store_mut(),
        authorities,
        parent,
        &call,
        &placement,
        &mut [&mut grapt_session::inbox::InboxProjector],
    )
    .map_err(|error| format!("the child's history could not be forked: {error}"))?;
    grapt_session::selection::select_agent_committed(
        inbox.store_mut(),
        authorities,
        &forked.session,
        agent,
        &mut [&mut grapt_session::SessionListProjector],
    )
    .map_err(|error| format!("the child agent could not be selected: {error}"))?;
    grapt_session::title::rename_session(
        inbox.store_mut(),
        authorities,
        &forked.session,
        description,
    )
    .map_err(|error| format!("the child task could not be named: {error}"))?;
    Ok(forked.session)
}

fn select_child_model(
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    selection: Option<serde_json::Value>,
) -> Result<Option<u64>, String> {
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
    .map_err(|error| format!("the child model could not be selected: {error}"))
}

fn mint_admission_ids(
    application: &ServerApplication,
) -> Result<(OperationId, SubagentOperationId, EffectiveGraphId), String> {
    let operation = OperationId::new(format!("opr_{}", application.ids.mint().as_str()))
        .ok_or("minted operation id is invalid")?;
    let subagent = SubagentOperationId::new(format!("sub_{}", application.ids.mint().as_str()))
        .ok_or("minted subagent id is invalid")?;
    let effective_graph = EffectiveGraphId::new(format!("efg_{}", application.ids.mint().as_str()))
        .ok_or("minted effective graph id is invalid")?;
    Ok((operation, subagent, effective_graph))
}
