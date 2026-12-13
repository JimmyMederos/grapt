use crate::{
    backend::{send_tracked, Backend, Command, Selection},
    ids::Preview,
    launch::Readiness,
    subagents,
    ui::Ui,
    views::RECENT_ROWS,
};
use grapt_client::wire::{SessionWireId, Spelled};

pub fn select_view(
    ui: &mut Ui,
    backend: &Backend,
    id: SessionWireId,
) -> Result<(), crate::backend::SendError> {
    let current = ui
        .session
        .agents
        .iter()
        .find(|a| a.current)
        .map(|a| a.row.id.clone());
    let selection = send_tracked(backend, Command::Select(Selection { id: id.clone() }))?;
    if let Some(session) = current.filter(|_| !ui.session.history.browsing) {
        ui.views.warm(Preview {
            session,
            rows: ui.transcript.recent_rows(RECENT_ROWS),
        });
    }
    ui.views.pending = Some(selection);
    // A checkpoint's follow-up hint belongs to the Session it ran in.
    ui.session.edit().checkpoint_next = None;
    let agent = ui.session.agents.iter().find(|a| a.row.id == id).cloned();
    ui.session_update(
        Some(id.clone()),
        agent
            .as_ref()
            .is_some_and(|a| subagents::running(&a.status)),
    );
    for member in &mut ui.session.edit().agents {
        member.current = member.row.id == id;
    }
    ui.permission_update(None);
    ui.forms = Default::default();
    ui.session.edit().queued = Default::default();
    ui.usage.edit().snapshot = Default::default();
    ui.permissions.edit().policy = None;
    ui.permissions.edit().bypass_permissions = false;
    ui.workspace.edit().mail_attention = None;
    ui.workspace.edit().continuity_attention = None;
    ui.session.edit().feedback = None;
    ui.session.edit().failed_execution = None;
    ui.session.edit().model = None;
    if matches!(
        ui.modal,
        Some(
            crate::ui::ActiveModal::Models(_)
                | crate::ui::ActiveModal::Sessions(_)
                | crate::ui::ActiveModal::Checkpoints(_)
        )
    ) {
        ui.modal = None;
    }
    ui.input.pending = None;
    ui.session.edit().prompt_ready = false;
    ui.session.edit().history.browsing = false;
    ui.navigation.reset();
    ui.launch.update(Readiness::Loading);
    ui.session.edit().title = agent
        .map(|a| a.row.title)
        .unwrap_or_else(|| id.spelled().into());
    ui.status = "Loading conversation…; draft editable".into();
    ui.transcript.update(true, 0, ui.views.rows(&id));
    Ok(())
}
