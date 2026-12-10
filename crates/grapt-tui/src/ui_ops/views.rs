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
        .agents
        .iter()
        .find(|a| a.current)
        .map(|a| a.row.id.clone());
    let selection = send_tracked(backend, Command::Select(Selection { id: id.clone() }))?;
    if let Some(session) = current.filter(|_| !ui.history.browsing) {
        ui.views.warm(Preview {
            session,
            rows: ui.transcript.recent_rows(RECENT_ROWS),
        });
    }
    ui.views.pending = Some(selection);
    // A checkpoint's follow-up hint belongs to the Session it ran in.
    ui.checkpoint_next = None;
    let agent = ui.agents.iter().find(|a| a.row.id == id).cloned();
    ui.session_update(
        Some(id.clone()),
        agent
            .as_ref()
            .is_some_and(|a| subagents::running(&a.status)),
    );
    for member in &mut ui.agents {
        member.current = member.row.id == id;
    }
    ui.permission_update(None);
    ui.forms = Default::default();
    ui.queued = Default::default();
    ui.usage = Default::default();
    ui.policy = None;
    ui.bypass_permissions = false;
    ui.mail_attention = None;
    ui.continuity_attention = None;
    ui.feedback = None;
    ui.failed_execution = None;
    ui.model = None;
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
    ui.pending = None;
    ui.prompt_ready = false;
    ui.history.browsing = false;
    ui.navigation.reset();
    ui.launch.update(Readiness::Loading);
    ui.title = agent
        .map(|a| a.row.title)
        .unwrap_or_else(|| id.spelled().into());
    ui.status = "Loading conversation…; draft editable".into();
    ui.transcript.update(true, 0, ui.views.rows(&id));
    Ok(())
}
