// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: existing admission and bounded prompt execution owners.

use super::*;
use grapt_session::ForkTurns;

pub(super) use grapt_extensions::tool_names::SPAWN_AGENT_TOOL;
pub(super) const SPAWN_AGENT_DESCRIPTION: &str = "Background child; returns agent_id. agent_type names a role; omitted inherits a child-capable parent; primary agents must name a child role. Permissions inherit. task_name: 1..64 [a-z0-9_]. worktree=true isolates HEAD (no parent edits), else shares cwd. fork_turns: all (default), positive count or none.";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct SpawnAgentArguments {
    pub(super) task_name: NonEmptyString,
    pub(super) message: NonEmptyString,
    pub(super) fork_turns: Option<NonEmptyString>,
    pub(super) worktree: Option<bool>,
    pub(super) agent_type: Option<NonEmptyString>,
}

impl ToolArguments for SpawnAgentArguments {
    const TOOL_NAME: &'static str = SPAWN_AGENT_TOOL;

    fn provider_schema() -> String {
        // Responses strict mode requires every published property. fork_turns
        // and worktree have safe defaults the model can fill; agent_type has
        // no safe invented name, so it must accept null to inherit the parent.
        serde_json::json!({"type":"object","additionalProperties":false,
            "properties":{
                "task_name":{"type":"string","minLength":1},
                "message":{"type":"string","minLength":1},
                "fork_turns":{"type":"string","minLength":1},
                "worktree":{"type":"boolean"},
                "agent_type":{"type":["string","null"],"minLength":1,"description":"Role name from the agent definitions; null inherits a child-capable parent; primary agents must name a subagent."}
            },
            "required":["task_name","message"]}).to_string()
    }
}

pub(super) use crate::application::tool_seam::SpawnAgentTask as SpawnTask;

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, AgentSpawnError> {
    let args: SpawnAgentArguments = decode_tool_input(input)?;
    if args.task_name.as_str().len() > 64
        || !args
            .task_name
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(AgentSpawnError::TaskName);
    }
    if args.message.as_str().trim().is_empty() || args.message.as_str().len() > 64 * 1024 {
        return Err(AgentSpawnError::MessageBounds);
    }
    let fork = args
        .fork_turns
        .as_ref()
        .map_or("all", |fork| fork.as_str().trim());
    let fork_turns = if fork.eq_ignore_ascii_case("none") {
        None
    } else if fork.eq_ignore_ascii_case("all") {
        Some(ForkTurns::All)
    } else {
        let turns = fork.parse().map_err(|_| AgentSpawnError::ForkTurns)?;
        Some(ForkTurns::Last(turns))
    };
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    let task = SpawnTask {
        task_name: args.task_name.into_inner(),
        message: args.message.into_inner(),
        worktree: args.worktree.unwrap_or(false),
        fork_turns,
        agent_type: args
            .agent_type
            .map(|name| {
                if !crate::agent_definitions::valid_name(name.as_str()) {
                    return Err(AgentSpawnError::AgentTypeName);
                }
                AgentId::new(name.into_inner()).ok_or(AgentSpawnError::InvalidAgentType)
            })
            .transpose()?,
    };
    let placement = if task.worktree {
        " (new detached worktree)"
    } else {
        ""
    };
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        resource: format!("{}{placement}: {}", task.task_name, task.message),
        target: EffectTarget::AgentSpawn(task),
        action: SPAWN_AGENT_TOOL.into(),
    })
}

pub(super) async fn run(
    seam: &crate::application::tool_seam::ChildSeam,
    scope: &runtime_context::CallScope,
    call: &ToolCallId,
    task: &SpawnTask,
    credential_environment: &[String],
) -> Result<Vec<u8>, AgentSpawnError> {
    let port = seam.port().ok_or(AgentSpawnError::Unbound)?;
    let (parent, agent, principal) = (&scope.session, &scope.agent, &scope.principal);
    port.spawn_agent(parent, agent, principal, call, task, credential_environment)
        .await
        .map_err(AgentSpawnError::Port)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AgentSpawnError {
    #[error("task_name must use 1–64 lowercase letters, digits or underscores")]
    TaskName,
    #[error("agent message must contain text and fit within 64 KiB")]
    MessageBounds,
    #[error("fork_turns must be all, none or a positive count of recent turns")]
    ForkTurns,
    #[error("agent_type must be a named agent")]
    AgentTypeName,
    #[error("agent_type is invalid")]
    InvalidAgentType,
    #[error("the child execution seam was never bound")]
    Unbound,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Port(#[from] crate::application::tool_seam::ToolPortError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_history_options_and_task_bounds_are_explicit() -> Result<(), String> {
        for raw in [
            serde_json::json!({"task_name":"read", "message":" "}),
            serde_json::json!({"task_name":"../read", "message":"read the diff"}),
            serde_json::json!({"task_name":"read", "message":"read", "fork_turns":"0"}),
            serde_json::json!({"task_name":"read", "message":"read", "fork_turns":"-3"}),
            serde_json::json!({"task_name":"read", "message":"read", "model":"other"}),
            serde_json::json!({"task_name":"a".repeat(65), "message":"read"}),
            serde_json::json!({"task_name":"read", "message":"read", "worktree":"true"}),
        ] {
            let input = BoundedToolInput::new(raw.to_string().into_bytes())
                .map_err(|error| error.to_string())?;
            assert!(prepare(Path::new("/tmp"), &input).is_err());
        }
        let last = |turns| std::num::NonZeroUsize::new(turns).map(ForkTurns::Last);
        for (fork, expected) in [
            (None, Some(ForkTurns::All)),
            (Some("none"), None),
            (Some("ALL"), Some(ForkTurns::All)),
            (Some("1"), last(1)),
            (Some(" 3 "), last(3)),
        ] {
            let mut raw = serde_json::json!({"task_name":"read_diff", "message":"read the diff"});
            if let Some(fork) = fork {
                raw["fork_turns"] = serde_json::json!(fork);
            }
            let input = BoundedToolInput::new(raw.to_string().into_bytes())
                .map_err(|error| error.to_string())?;
            let prepared = prepare(Path::new("/tmp"), &input).map_err(|error| error.to_string())?;
            let EffectTarget::AgentSpawn(task) = prepared.target else {
                return Err("spawn target".into());
            };
            assert_eq!(task.fork_turns, expected);
        }
        Ok(())
    }

    #[test]
    fn worktree_choice_is_explicit_and_bound_to_the_prepared_effect() -> Result<(), String> {
        for choice in [None, Some(false), Some(true)] {
            let mut raw = serde_json::json!({"task_name":"read", "message":"inspect file.txt"});
            if let Some(choice) = choice {
                raw["worktree"] = choice.into();
            }
            let input = BoundedToolInput::new(raw.to_string().into_bytes())
                .map_err(|error| error.to_string())?;
            let effect = prepare(Path::new("/tmp"), &input).map_err(|error| error.to_string())?;
            let EffectTarget::AgentSpawn(task) = effect.target else {
                return Err("spawn prepared another effect".into());
            };
            assert_eq!(task.worktree, choice == Some(true));
            assert_eq!(
                effect.resource.contains("new detached worktree"),
                task.worktree
            );
        }
        Ok(())
    }

    #[test]
    fn strict_mode_null_fill_inherits_the_parent_agent() -> Result<(), String> {
        let mut schema: serde_json::Value =
            serde_json::from_str(&SpawnAgentArguments::provider_schema())
                .map_err(|error| error.to_string())?;
        for keyword in ["anyOf", "oneOf", "allOf"] {
            assert!(schema.get(keyword).is_none());
        }
        // The hosted Responses route forces every published property; the
        // only invented-value trap is agent_type, so it alone accepts null.
        schema["required"] = serde_json::json!([
            "task_name",
            "message",
            "fork_turns",
            "worktree",
            "agent_type"
        ]);
        let value = serde_json::json!({"task_name":"probe","message":"ping","fork_turns":"all","worktree":false,"agent_type":null});
        schema::validate(
            &schema.to_string(),
            &serde_json::to_vec(&value).map_err(|error| error.to_string())?,
        )?;
        let input = BoundedToolInput::new(value.to_string().into_bytes())
            .map_err(|error| error.to_string())?;
        let prepared = prepare(Path::new("/tmp"), &input).map_err(|error| error.to_string())?;
        let EffectTarget::AgentSpawn(task) = prepared.target else {
            return Err("spawn prepared another effect".into());
        };
        assert_eq!(task.agent_type, None);
        assert_eq!(task.fork_turns, Some(ForkTurns::All));
        assert!(!task.worktree);
        Ok(())
    }
}
