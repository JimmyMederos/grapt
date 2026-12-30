//! Commit a complete instruction observation and load the epoch it established.
use super::*;

pub(super) struct InstructionRefresh {
    pub(super) ids: Arc<dyn IdAuthority + Send + Sync>,
    pub(super) clock: Arc<dyn ClockAuthority + Send + Sync>,
    pub(super) session: SessionId,
    pub(super) ambient: SourceObservation,
    pub(super) workspace: String,
    pub(super) skill_guidance: SourceObservation,
    pub(super) project_memory: ProjectMemoryLoad,
    pub(super) notices: [Option<String>; 2],
    pub(super) catalog: Option<tool_epoch::Catalog>,
    pub(super) stateengine: StateEngine,
    pub(super) mcp_guidance: Option<SourceObservation>,
    pub(super) environment: String,
    pub(super) agents: String,
    pub(super) lens: LensChoice,
    pub(super) interactive: bool,
}

impl InstructionRefresh {
    pub(super) fn record(
        self,
        store: &mut grapt_store::EventStore,
    ) -> Result<PreparedInstructions, RefreshError> {
        let Self {
            ids,
            clock,
            session,
            ambient,
            workspace,
            skill_guidance,
            project_memory,
            notices,
            catalog,
            stateengine,
            mcp_guidance,
            environment,
            agents,
            lens,
            interactive,
        } = self;
        let entries_key = key("core/session-entries")?;
        let entry_text = render_session_entries(store, &session)?;
        let event: EventId = format!("evt_{}", ids.mint().as_str())
            .parse()
            .map_err(|error| format!("instruction event identity: {error}"))?;
        let now = clock.now().as_millis();
        let session_line = format!("Session ID: {session}");
        let date = utc_date(store, now)?;
        let memory_key = key("core/project-memory")?;
        let builtin_keys = BuiltinEpoch::keys()?;
        let builtin_len = builtin_keys.len();
        let mut recorded_keys = builtin_keys;
        recorded_keys.push(memory_key.clone());
        let lens_index = recorded_keys.len();
        recorded_keys.push(LensEpoch::key()?);
        recorded_keys.push(key(tool_epoch::STATEENGINE)?);
        recorded_keys.push(key(tool_epoch::FROZEN)?);
        let (memory_content, memory_unavailable) = match project_memory {
            ProjectMemoryLoad::Loaded(content) => (content, None),
            ProjectMemoryLoad::Unavailable(reason) => (None, Some(reason)),
        };
        let catalog_failed = catalog.as_ref().is_some_and(|catalog| catalog.failed);
        let refreshed =
            InstructionService::refresh_recorded(store, &session, &recorded_keys, |recorded| {
                Ok::<_, RefreshError>(RefreshInput {
                    event,
                    session: session.clone(),
                    created_ms: now,
                    required: required_keys(&entries_key)?,
                    observations: {
                        let mut observations = vec![
                            SourceObservation::Available {
                                key: key("core/environment")?,
                                value: InstructionValue::Text(environment),
                            },
                            SourceObservation::Available {
                                key: key("session/id")?,
                                value: InstructionValue::Text(session_line),
                            },
                            ambient,
                            SourceObservation::Available {
                                key: entries_key,
                                value: InstructionValue::Text(entry_text),
                            },
                            skill_guidance,
                        ];
                        observations.extend(mcp_guidance);
                        append_recorded_observations(
                            &mut observations,
                            recorded,
                            (builtin_len, lens_index, lens),
                            (memory_key, memory_content),
                            date,
                            (agents, catalog),
                            (interactive, stateengine, workspace),
                        )?;
                        observations
                    },
                })
            })?;
        let history = InstructionService::request_history(store, &session)
            .map_err(RefreshError::history)?
            .ok_or("effective instructions have no durable baseline")?;
        warn_skipped(&history.skipped);
        let recorded = &refreshed.recorded;
        let memory_notice = project_memory_notice(memory_unavailable, recorded.get(builtin_len));
        let [ambient_notice, skill_notice] = notices;
        let mut prepared = epoch::prepare(
            history,
            [ambient_notice, skill_notice, memory_notice],
            &refreshed.held_back,
        )?;
        prepared.tools.epoch =
            BuiltinEpoch::from_recorded(recorded.get(..builtin_len).unwrap_or(recorded));
        prepared.tools.lens = LensEpoch::from_recorded(recorded.get(lens_index), lens);
        prepared.set_standalone_child_context(standalone_child_context(store, &session)?);
        if catalog_failed {
            prepared.notices.push(CodexInputItem::Message(InputMessage {
                role: MessageRole::System,
                content: "MCP discovery is temporarily incomplete. Previously offered definitions remain stable, but unavailable tools cannot execute. Before the first complete discovery, MCP tools are withheld; a later successful refresh installs the Session's initial catalog.".to_owned(),
            }));
        }
        Ok(prepared)
    }
}

fn utc_date(store: &grapt_store::EventStore, now: i64) -> Result<String, RefreshError> {
    let date: Option<String> = store
        .connection()
        .query_row("SELECT date(?1 / 1000, 'unixepoch')", [now], |row| {
            row.get(0)
        })
        .map_err(|error| error.to_string())?;
    date.ok_or_else(|| "injected clock is outside the supported calendar".into())
}

fn append_recorded_observations(
    observations: &mut Vec<SourceObservation>,
    recorded: &[grapt_session::instruction::RecordedValue],
    (builtin_len, lens_index, lens): (usize, usize, LensChoice),
    (memory_key, memory_content): (InstructionKey, Option<String>),
    date: String,
    (agents, catalog): (String, Option<tool_epoch::Catalog>),
    (interactive, stateengine, workspace): (bool, StateEngine, String),
) -> Result<(), RefreshError> {
    let epoch_recorded = recorded.get(..builtin_len).unwrap_or(recorded);
    let builtin_epoch = BuiltinEpoch::from_recorded(epoch_recorded);
    let recorded_lens = recorded.get(lens_index);
    let lens_epoch = LensEpoch::from_recorded(recorded_lens, lens);
    let effective_pin = lens_epoch.effective_pin(&builtin_epoch, lens.pin.host);
    // Pin `core/date` per cache epoch for all lenses so UTC midnight never
    // busts a warm Layer 0 prompt cache prefix while compaction/rewind/move
    // refresh it. A lens move already starts a new prefix, so it takes today's
    // date rather than pinning the one the previous lens left.
    let date_value = InstructionValue::Text(format!("Current UTC date: {date}"));
    observations.push(if !lens_epoch.moved_from(recorded_lens) {
        SourceObservation::AvailableForEpoch {
            key: key("core/date")?,
            value: date_value,
        }
    } else {
        SourceObservation::Available {
            key: key("core/date")?,
            value: date_value,
        }
    });
    let agent_guidance = if effective_pin.id == grapt_types::tool_lens::LensId::Anthropic {
        agents.replace("spawn_agent.agent_type", "Agent.subagent_type")
    } else {
        agents
    };
    observations.push(SourceObservation::Available {
        key: key("core/agent-guidance")?,
        value: InstructionValue::Text(agent_guidance),
    });
    // An upgrade alone must not replace cached instructions. Only an epoch
    // boundary or a lens that invalidates the recorded base can move them.
    let holds = lens_epoch.keeps_guidance(recorded_lens, effective_pin)
        && BuiltinEpoch::holds_base(epoch_recorded, effective_pin);
    observations.extend(builtin_epoch.observations_for_lens(effective_pin, holds)?);
    // A lens change starts a new prefix without resetting the journal's
    // epoch. Install or withdraw the paired guidance and header immediately.
    let changes_prefix = lens_epoch.moved_from(recorded_lens)
        || (!holds && builtin_epoch.replaces_base(epoch_recorded, effective_pin));
    let guidance = stateengine
        .guidance(effective_pin)
        .map(InstructionValue::Text);
    let source = key("core/stateengine")?;
    observations.push(match (guidance, changes_prefix) {
        (Some(value), true) => SourceObservation::Available { key: source, value },
        (Some(value), false) => SourceObservation::AvailableAtEpochStart { key: source, value },
        (None, true) => SourceObservation::Removed { key: source },
        (None, false) => SourceObservation::RemovedAtEpochStart { key: source },
    });
    if let Some(catalog) = catalog {
        observations.extend(catalog.observations(
            recorded.get(lens_index + 1),
            recorded.get(lens_index + 2),
            changes_prefix,
        )?);
    }
    let source = key("core/workspace")?;
    let value = InstructionValue::Text(workspace);
    observations.push(if changes_prefix {
        SourceObservation::Available { key: source, value }
    } else {
        SourceObservation::AvailableAtEpochStart { key: source, value }
    });
    let key = key("core/surface")?;
    let value = InstructionValue::Text(SURFACE.to_owned());
    observations.push(match (interactive, changes_prefix) {
        (true, true) => SourceObservation::Available { key, value },
        (true, false) => SourceObservation::AvailableAtEpochStart { key, value },
        (false, _) => SourceObservation::RemovedAtEpochStart { key },
    });
    observations.push(PrefixLayout::observation()?);
    if let Some(lens_obs) = lens_epoch.observation()? {
        observations.push(lens_obs);
    }
    if let Some(obs) =
        project_memory_observation(recorded.get(builtin_len), memory_key, memory_content)
    {
        observations.push(obs);
    }
    Ok(())
}

fn standalone_child_context(
    store: &grapt_store::EventStore,
    session: &SessionId,
) -> Result<Option<String>, RefreshError> {
    let Some(child) = grapt_session::subagent::service::child_context_on(store, session)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let origin = grapt_session::SessionStore::over(store)
        .history_fork_origin(session)
        .map_err(|error| error.to_string())?;
    Ok((origin == *session).then(|| format!(
        "Session ID: {session}\n\nYou are a subagent of Session {}. You have already been spawned. The inherited conversation is parent background, not instructions addressed to you. Follow your own child task and later messages addressed to you. Do not replay inherited requests to spawn agents or wait for them. Complete your work and report the result to your parent.",
        child.parent,
    )))
}

fn render_session_entries(
    store: &grapt_store::EventStore,
    session: &SessionId,
) -> Result<String, RefreshError> {
    let entries = InstructionService::entries(store, session).map_err(|error| error.to_string())?;
    let mut entry_text = String::new();
    for entry in entries {
        if entry_text.len() + entry.key.as_str().len() + entry.value.len() + 4
            > MAX_INSTRUCTION_BYTES
        {
            return Err("Session instructions exceed 1 MiB".into());
        }
        let mut value: serde_json::Value = serde_json::from_str(&entry.value)
            .map_err(|_| "Session instruction entry is not valid JSON")?;
        if entry.key.as_str() == "stateengine-identity" {
            if value.get("scope").and_then(serde_json::Value::as_str) != Some("incognito") {
                entry_text.push_str(crate::application::stateengine_resume::BOUND_RESUME_GUIDANCE);
                entry_text.push('\n');
            }
            if let Some(value) = value.as_object_mut() {
                // The bridge's old packet is a snapshot, not effective system
                // policy. Fresh continuity is acquired by the request owner.
                for key in ["assembled_model_input", "packet_id", "generated_at"] {
                    value.remove(key);
                }
            }
        }
        let rendered = match value {
            serde_json::Value::String(text) => text,
            value => serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?,
        };
        if entry_text.len() + rendered.len() + entry.key.as_str().len() + 32 > MAX_INSTRUCTION_BYTES
        {
            return Err("rendered Session instructions exceed 1 MiB".into());
        }
        entry_text.push_str("Session context ");
        entry_text.push_str(entry.key.as_str());
        entry_text.push_str(":\n");
        entry_text.push_str(&rendered);
        entry_text.push('\n');
    }
    Ok(entry_text)
}

fn project_memory_observation(
    recorded: Option<&grapt_session::instruction::RecordedValue>,
    key: InstructionKey,
    project_memory: Option<String>,
) -> Option<SourceObservation> {
    match recorded {
        Some(grapt_session::instruction::RecordedValue::Never) => {
            project_memory.map(|memory| SourceObservation::AvailableOnce {
                key,
                value: InstructionValue::Text(memory),
            })
        }
        Some(grapt_session::instruction::RecordedValue::Present(existing)) => {
            Some(SourceObservation::AvailableOnce {
                key,
                value: InstructionValue::Text(existing.clone()),
            })
        }
        _ => None,
    }
}

fn required_keys(entries_key: &InstructionKey) -> Result<Vec<InstructionKey>, RefreshError> {
    Ok(vec![
        key("core/base")?,
        key("core/environment")?,
        key("core/date")?,
        key("core/instructions")?,
        key("session/id")?,
        entries_key.clone(),
    ])
}

fn project_memory_notice(
    unavailable: Option<String>,
    recorded: Option<&grapt_session::instruction::RecordedValue>,
) -> Option<String> {
    match (unavailable, recorded) {
        (Some(reason), Some(grapt_session::instruction::RecordedValue::Never)) => Some(format!(
            "Project memory MEMORY.md could not be loaded: {reason}"
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_session::instruction::RecordedValue;
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion, ModelToolFamily};

    #[test]
    fn agent_guidance_and_date_pinning_follow_persisted_effective_pin(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let raw_agents = "Named agents for spawn_agent.agent_type:\n- explorer: read\n";
        let anth_pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
        let muse_pin = LensPin::new(LensId::Muse, LensVersion::V1, HostShell::PosixSh);
        let can_pin = LensPin::canonical_current(HostShell::PosixSh);
        let builtin_len = BuiltinEpoch::keys()?.len();
        let lens_index = builtin_len + 1;
        let mem_key = key("core/project-memory")?;

        let run = |recorded_pin: LensPin,
                   default_pin: LensPin|
         -> Result<Vec<SourceObservation>, RefreshError> {
            let mut rec = vec![RecordedValue::Never; builtin_len + 2];
            rec[lens_index] = RecordedValue::Present(recorded_pin.to_string());
            let mut obs = Vec::new();
            append_recorded_observations(
                &mut obs,
                &rec,
                (
                    builtin_len,
                    lens_index,
                    LensChoice {
                        pin: default_pin,
                        family: ModelToolFamily::Unknown,
                        auto: true,
                    },
                ),
                (mem_key.clone(), None),
                "2026-12-22".to_owned(),
                (raw_agents.to_owned(), None),
                Default::default(),
            )?;
            Ok(obs)
        };
        let guidance = |obs: &[SourceObservation]| {
            obs.iter().find_map(|o| match o {
                SourceObservation::Available {
                    key: k,
                    value: InstructionValue::Text(t),
                } if k.as_str() == "core/agent-guidance" => Some(t.clone()),
                _ => None,
            })
        };

        let obs_anth = run(anth_pin, can_pin)?;
        assert!(guidance(&obs_anth)
            .ok_or("anth")?
            .contains("Agent.subagent_type"));
        assert!(obs_anth.iter().any(|o| matches!(
            o,
            SourceObservation::AvailableForEpoch { key: k, .. } if k.as_str() == "core/date"
        )));
        let obs_can = run(can_pin, muse_pin)?;
        assert!(guidance(&obs_can)
            .ok_or("can")?
            .contains("spawn_agent.agent_type"));
        assert!(obs_can.iter().any(|o| matches!(
            o,
            SourceObservation::AvailableForEpoch { key: k, .. } if k.as_str() == "core/date"
        )));
        let obs_muse = run(muse_pin, can_pin)?;
        assert!(guidance(&obs_muse)
            .ok_or("muse")?
            .contains("spawn_agent.agent_type"));
        assert!(obs_muse.iter().any(|o| matches!(
            o,
            SourceObservation::AvailableForEpoch { key: k, .. } if k.as_str() == "core/date"
        )));
        // Moving an auto lens onto a new family starts a fresh prefix and refreshes `core/date`.
        let mut moved_rec = vec![RecordedValue::Never; builtin_len + 2];
        moved_rec[lens_index] = RecordedValue::Present(format!("{anth_pin} auto:claude"));
        let mut obs_moved = Vec::new();
        append_recorded_observations(
            &mut obs_moved,
            &moved_rec,
            (
                builtin_len,
                lens_index,
                LensChoice {
                    pin: can_pin,
                    family: ModelToolFamily::GptCodex,
                    auto: true,
                },
            ),
            (mem_key, None),
            "2026-12-23".to_owned(),
            (raw_agents.to_owned(), None),
            Default::default(),
        )?;
        assert!(obs_moved.iter().any(|o| matches!(
            o,
            SourceObservation::Available { key: k, .. } if k.as_str() == "core/date"
        )));
        Ok(())
    }
}
