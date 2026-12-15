//! Unit tests for the cohesive Client subsystem state structs.

use crate::client::authority_state::AuthorityState;
use crate::client::effort::LaunchEffort;
use crate::client::held_input::PendingPrompt;
use crate::client::mcp_state::McpState;
use crate::client::project_catalogs::ProjectCatalogs;
use crate::client::session_store::{SessionStore, RETAINED_VIEWS};
use crate::client::submission_state::SubmissionState;
use crate::client::workspace_state::WorkspaceState;
use crate::client::{ClientError, SessionSummary};
use crate::projection::SessionView;
use crate::wire::{
    agent_id, form_id, message_id, model_id, project_id, provider_id, session_id, FormLocation,
    FormOwner, FormRow, ModelCapabilities, ModelRow, ProjectRow, SubmissionOrigin, UsageDays,
    WorkspaceDiff,
};

#[test]
fn retain_recent_views_evicts_oldest_non_selected_beyond_bound(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut store = SessionStore::default();
    let selected = session_id("ses_keep_selected")?;
    store
        .views
        .insert(selected.clone(), SessionView::new(&selected));
    assert!(store
        .retain_recent_views(&selected, Some(&selected))
        .is_empty());

    let mut evicted = Vec::new();
    for i in 0..=RETAINED_VIEWS {
        let id = session_id(&format!("ses_view_{i:02}"))?;
        store.views.insert(id.clone(), SessionView::new(&id));
        evicted.extend(store.retain_recent_views(&id, Some(&selected)));
    }

    assert_eq!(store.views.len(), RETAINED_VIEWS);
    assert_eq!(store.view_order().len(), RETAINED_VIEWS);
    assert!(store.views.contains_key(&selected));
    assert_eq!(evicted.len(), 2);
    assert!(!evicted.contains(&selected));
    Ok(())
}

#[test]
fn forget_clears_summary_view_and_lru_order_together() -> Result<(), Box<dyn std::error::Error>> {
    let mut store = SessionStore::default();
    let target = session_id("ses_forget_target")?;
    let other = session_id("ses_forget_other")?;
    store.upsert_front(
        SessionSummary {
            id: target.clone(),
            title: "target".into(),
            parent: None,
            detail: Default::default(),
        },
        16,
    );
    store.upsert_front(
        SessionSummary {
            id: other.clone(),
            title: "other".into(),
            parent: None,
            detail: Default::default(),
        },
        16,
    );
    store
        .views
        .insert(target.clone(), SessionView::new(&target));
    store.retain_recent_views(&target, None);

    store.forget(&target);

    assert_eq!(store.sessions.len(), 1);
    assert_eq!(store.sessions[0].id, other);
    assert!(!store.views.contains_key(&target));
    assert!(!store.view_order().contains(&target));
    Ok(())
}

#[test]
fn rebind_watch_owner_clears_when_owner_changes_or_forced() -> Result<(), Box<dyn std::error::Error>>
{
    let mut state = McpState::default();
    let s1 = session_id("ses_mcp_1")?;
    let s2 = session_id("ses_mcp_2")?;
    let loc = FormLocation {
        project: project_id("prj_a")?,
        directory: "/work/a".into(),
    };
    let watch: grapt_api::wire::McpResourceWatchDto = serde_json::from_value(serde_json::json!({
        "server": "docs",
        "uri": "file:///README.md",
        "updated": false,
    }))?;

    // Bind initial owner and retain a watch.
    state.rebind_watch_owner((Some(s1.clone()), loc.clone()), false);
    state.watches.push(watch.clone());
    assert!(state.watch_owner_matches(&Some(s1.clone()), Some(&loc)));
    assert!(!state.watch_owner_matches(&Some(s2.clone()), Some(&loc)));

    // Same owner without force_clear preserves watches.
    state.rebind_watch_owner((Some(s1.clone()), loc.clone()), false);
    assert_eq!(state.watches, vec![watch.clone()]);

    // Same owner with force_clear clears watches.
    state.rebind_watch_owner((Some(s1.clone()), loc.clone()), true);
    assert!(state.watches.is_empty());

    // Changing owner without force_clear clears watches and updates owner.
    state.watches.push(watch);
    state.rebind_watch_owner((Some(s2.clone()), loc.clone()), false);
    assert!(state.watches.is_empty());
    assert!(state.watch_owner_matches(&Some(s2), Some(&loc)));
    assert!(!state.watch_owner_matches(&Some(s1), Some(&loc)));

    state.set_refusal("bad config");
    assert_eq!(state.refusal(), Some("bad config"));
    state.clear_for_location_switch();
    assert!(state.refusal().is_none());
    assert!(state.servers.is_empty());
    assert!(state.login.is_none());
    assert!(state.approval.is_none());
    Ok(())
}

#[test]
fn forget_session_clears_pending_rewind_and_undo_only_for_target(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut state = SubmissionState::default();
    let target = session_id("ses_sub_target")?;
    let other = session_id("ses_sub_other")?;
    state.pending.insert(
        target.clone(),
        PendingPrompt {
            text: "hello".into(),
            files: Vec::new(),
            id: message_id("msg_sub_1")?,
            origin: SubmissionOrigin::Composer,
        },
    );
    state.pending.insert(
        other.clone(),
        PendingPrompt {
            text: "keep".into(),
            files: Vec::new(),
            id: message_id("msg_sub_2")?,
            origin: SubmissionOrigin::Composer,
        },
    );
    state.rewind_uncertain = Some(target.clone());
    state.undo.uncertain = Some(target.clone());
    state.undo.review_open = true;

    state.forget_session(&target);

    assert!(!state.has_pending(&target));
    assert!(state.has_pending(&other));
    assert!(state.rewind_uncertain.is_none());
    assert!(state.undo.uncertain.is_none());
    assert!(!state.undo.review_open);
    Ok(())
}

#[test]
fn project_catalogs_enforces_selection_and_launch_invariants(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut catalogs = ProjectCatalogs::default();
    let project_a = ProjectRow {
        id: project_id("prj_a")?,
        worktree: "/work/a".into(),
        name: None,
    };
    let project_b = ProjectRow {
        id: project_id("prj_b")?,
        worktree: "/work/b".into(),
        name: None,
    };
    let model = ModelRow {
        id: model_id("m1")?,
        provider_id: provider_id("p1")?,
        name: "Model 1".into(),
        enabled: true,
        variant: None,
        default_effort: None,
        context_window: None,
        capabilities: ModelCapabilities {
            tools: Some(true),
            input_text: Some(true),
            output_text: Some(true),
        },
    };
    catalogs.set_launch_offer("/work/a/sub".into(), project_a.clone());
    assert!(catalogs.launch_project_matches(&project_a));
    assert!(catalogs.launch_project_conflicts(&project_b));

    catalogs.select_project(project_a.clone());
    assert_eq!(catalogs.creation_directory(), Some("/work/a/sub"));
    assert!(!catalogs.ready_to_chat());

    catalogs.set_agent(Some(agent_id("build")?));
    catalogs.set_launch_effort(Some(LaunchEffort {
        level: "high".into(),
        session: None,
    }));
    catalogs.select_model(model);
    assert!(catalogs.ready_to_chat());
    assert!(!catalogs.has_launch_effort());

    // Switching projects clears agent and model choices.
    catalogs.select_project(project_b);
    assert!(!catalogs.ready_to_chat());
    assert!(catalogs.agent().is_none());
    assert!(catalogs.model().is_none());
    assert_eq!(catalogs.creation_directory(), Some("/work/b"));
    Ok(())
}

#[test]
fn authority_and_workspace_state_enforce_location_scoping() -> Result<(), Box<dyn std::error::Error>>
{
    let mut authority = AuthorityState::default();
    let loc = FormLocation {
        project: project_id("prj_loc")?,
        directory: "/work/loc".into(),
    };
    let other_loc = FormLocation {
        project: project_id("prj_other")?,
        directory: "/work/other".into(),
    };
    let global_form = FormRow {
        id: form_id("frm_000000000001")?,
        owner: FormOwner::Global,
        title: "global".into(),
        fields: Vec::new(),
        metadata: Default::default(),
    };
    let session_form = FormRow {
        id: form_id("frm_000000000002")?,
        owner: FormOwner::Session(session_id("ses_owned")?),
        title: "session".into(),
        fields: Vec::new(),
        metadata: Default::default(),
    };
    authority.set_location_forms(loc.clone(), vec![global_form.clone(), session_form], 8);
    assert_eq!(authority.location_forms(Some(&loc)).len(), 1);
    assert!(authority.location_forms(Some(&other_loc)).is_empty());
    authority.settle_location_form(&global_form.id);
    assert!(authority.location_forms(Some(&loc)).is_empty());

    let mut workspace = WorkspaceState::default();
    workspace.set_status_account(Ok(Some("acct".into())));
    workspace.set_workspace_diff(Ok(Some(WorkspaceDiff {
        is_git: true,
        text: "diff".into(),
    })));
    workspace.set_usage_days(Ok(UsageDays {
        from: "2026-01-01".into(),
        to: "2026-01-07".into(),
        sessions: 1,
        unreadable: 0,
        undated: 0,
        truncated: false,
        days: Vec::new(),
    }));
    workspace.clear_for_location_switch();
    assert_eq!(workspace.status_account(), Ok(None));
    assert_eq!(workspace.workspace_diff(), Ok(None));
    assert!(matches!(workspace.usage_days(), Some(Ok(_))));
    workspace.set_status_account(Err(ClientError::NoProject));
    assert!(workspace.status_account().is_err());
    Ok(())
}
