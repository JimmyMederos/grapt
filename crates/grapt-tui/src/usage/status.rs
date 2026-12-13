//! The facts the Status tab states: which Session this window shows and
//! where, the agent and model answering, the approvals in force, context
//! use, and how the service and StateEngine are reached.

use super::tabs::tokens;
use crate::ui::{Permissions, Session, Workspace};
use grapt_client::wire::Spelled;

pub(super) fn rows(
    session: &Session,
    workspace: &Workspace,
    permissions: &Permissions,
) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    let title = crate::chrome::title(&session.title);
    rows.push((
        "Session",
        if title.is_empty() {
            "Untitled".into()
        } else {
            title
        },
    ));
    if let Some(directory) = &workspace.directory {
        rows.push(("Directory", directory.clone()));
    }
    rows.push((
        "Branch",
        workspace
            .git_branch
            .clone()
            .unwrap_or_else(|| "unknown".into()),
    ));
    let helpers = crate::subagents::family(&session.agents)
        .len()
        .saturating_sub(1);
    let agent = session
        .active_agent_name()
        .unwrap_or_else(|| "unknown".into());
    rows.push((
        "Agent",
        match helpers {
            0 => agent,
            1 => format!("{agent} · 1 helper"),
            n => format!("{agent} · {n} helpers"),
        },
    ));
    match &session.model {
        Some(model) => {
            rows.push(("Model", crate::models::chip(Some(model), 60)));
            rows.push(("Provider", model.provider_id.spelled().to_owned()));
        }
        None => rows.push(("Model", "not selected".into())),
    }
    rows.push((
        "Approvals",
        permissions
            .mode_label()
            .unwrap_or_else(|| "not reported".into()),
    ));
    let context = session
        .agents
        .iter()
        .find(|agent| agent.current)
        .map(|agent| &agent.context);
    rows.push((
        "Context",
        match context.and_then(|c| c.used.zip(c.capacity)) {
            Some((used, capacity)) if capacity > 0 => format!(
                "{} / {} · {}% used",
                tokens(used),
                tokens(capacity),
                used.saturating_mul(100) / capacity
            ),
            _ => "not reported".into(),
        },
    ));
    rows.push((
        "Connection",
        match session.link {
            crate::ids::Link::Connected => "connected".into(),
            crate::ids::Link::Reconnecting(Some(attempt)) => {
                format!("reconnecting · attempt {attempt}")
            }
            crate::ids::Link::Reconnecting(None) => "reconnecting".into(),
            crate::ids::Link::Offline => "offline".into(),
        },
    ));
    let se = &workspace.stateengine;
    rows.push((
        "StateEngine",
        match (&se.active_project, se.available) {
            (Some(project), true) => format!("{} · {} seats", project.name, se.seats.len()),
            (None, true) => "running · this directory is not a project".into(),
            (_, false) => "not running".into(),
        },
    ));
    rows
}
