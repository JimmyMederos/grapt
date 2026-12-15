//! Operator revocation preserves the selected exact resource across wrapped rows.
use grapt_client::contract::{Operation, PermissionOperation, SessionOperation};
use grapt_client::transport::{Transport, TransportError, WireRequest, WireResponse};
use grapt_client::{Bounds, Client, ContractDouble};
use serde_json::{json, Value};

#[derive(Debug)]
struct Peer {
    inner: ContractDouble,
    resource: String,
    revoked: Vec<Value>,
    prompts: usize,
}

impl Transport for Peer {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        let body = match request.operation() {
            Operation::Permission(PermissionOperation::SandboxGrantList) => {
                let grants = if self.revoked.len() < 2 {
                    vec![json!({"scope":"session","resource":self.resource})]
                } else {
                    Vec::new()
                };
                json!({"data":grants})
            }
            Operation::Permission(PermissionOperation::SandboxGrantRevoke) => {
                let request: Value = serde_json::from_slice(request.body().unwrap_or_default())
                    .map_err(|error| TransportError::Io {
                        reason: error.to_string(),
                    })?;
                self.revoked.push(request);
                json!({"state":if self.revoked.len() == 1 {"pending"} else {"complete"},
                    "message":if self.revoked.len() == 1 {"Withdrawal pending"} else {"Consent withdrawn"}})
            }
            Operation::Session(SessionOperation::Prompt) => {
                self.prompts += 1;
                return self.inner.call(request);
            }
            _ => return self.inner.call(request),
        };
        Ok(WireResponse {
            status: 200,
            body: serde_json::to_vec(&body).map_err(|error| TransportError::Io {
                reason: error.to_string(),
            })?,
        })
    }
}

crate::test_support::delegate_connection!(Peer);

#[test]
fn native_permissions_keys_revoke_the_exact_resource_and_refuse_a_stale_session(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        backend::{commands, Command},
        keys::handle_key,
        ui::Ui,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let resource = format!("/workspace/{}literal[*].txt", "long-folder/".repeat(30));
    let mut client = Client::new(
        Peer {
            inner: ContractDouble::new(),
            resource: resource.clone(),
            revoked: Vec::new(),
            prompts: 0,
        },
        Bounds::PRODUCTION,
    );
    client.refresh_projects()?;
    let project = client.projects().first().cloned().ok_or("project")?;
    client.select_project(&project)?;
    let agent = client.agents().first().ok_or("agent")?.id.clone();
    client.select_agent(&agent)?;
    let model = client
        .models()
        .iter()
        .find(|row| row.enabled)
        .cloned()
        .ok_or("model")?;
    client.select_model(&model)?;
    let session = client.create_session()?;
    let (backend, receiver, _ready) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.launch.readiness = crate::launch::Readiness::Ready;
    ui.session.edit().prompt_ready = true;
    ui.session_update(Some(session.clone()), false);
    ui.input.composer.insert_str("/permissions");
    handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    let text = loop {
        match receiver.try_recv()? {
            Command::Submit(text) => break text,
            Command::Commands => {}
            other => return Err(format!("Unexpected operator command: {other:?}").into()),
        }
    };
    let done = commands::execute_now(&mut client, &text).ok_or("permissions command missing")?;
    ui.command_update(done);
    assert!(matches!(ui.modal, Some(crate::ui::ActiveModal::Grants(_))));
    handle_key(
        KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    let Command::RevokeGrant(request) = receiver.try_recv()? else {
        return Err("No operator revocation".into());
    };
    assert_eq!(request.session, session);
    let stale = super::Request {
        session: request.session.clone(),
        grant: request.grant.clone(),
    };
    ui.command_update(commands::revoke_grant_now(&mut client, request));
    assert!(client.sandbox_grants()?.is_some_and(|rows| rows.is_empty()));
    assert_eq!(
        client.peer_mut().revoked,
        vec![json!({"scope":"session","resource":resource}); 2]
    );
    client.create_session()?;
    let refused = commands::revoke_grant_now(&mut client, stale);
    assert!(refused.notice.contains("Session changed"));
    assert_eq!(client.peer_mut().revoked.len(), 2);
    assert_eq!(
        client.peer_mut().prompts,
        0,
        "Operator revocation submitted a model prompt"
    );
    Ok(())
}

#[test]
fn permissions_modal_switches_modes_and_shift_tab_cycles_safe_presets(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::{backend::Command, keys::handle_key, ui::Ui};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (backend, receiver, _ready) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.launch.readiness = crate::launch::Readiness::Ready;
    ui.session.edit().prompt_ready = true;
    ui.permissions.edit().policy = Some("Preset: default | effective: inspect".into());
    // Shift+Tab with no focusable tools cycles safe presets inspect -> author.
    handle_key(
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        &mut ui,
        &backend,
    )?;
    assert!(matches!(
        receiver.try_recv()?,
        Command::Submit(cmd) if cmd == "/permissions author"
    ));
    // Open interactive /permissions modal with 0 grants: cursor starts on effective mode (inspect).
    let snap = super::Snapshot {
        session: grapt_client::wire::session_id("ses_perm_modal")?,
        rows: Ok(Vec::new()),
        policy: "Preset: default | effective: inspect".into(),
        notice: String::new(),
    };
    ui.modal = Some(crate::ui::ActiveModal::Grants(super::Pane::new(snap)));
    // Down once -> author, Enter -> submits /permissions author and closes modal.
    handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert!(ui.modal.is_none());
    assert!(matches!(
        receiver.try_recv()?,
        Command::Submit(cmd) if cmd == "/permissions author"
    ));
    // Bypass requires explicit second Enter confirmation.
    let snap2 = super::Snapshot {
        session: grapt_client::wire::session_id("ses_perm_modal")?,
        rows: Ok(Vec::new()),
        policy: "Preset: default | effective: maintainer".into(),
        notice: String::new(),
    };
    ui.modal = Some(crate::ui::ActiveModal::Grants(super::Pane::new(snap2)));
    handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert!(
        ui.modal.is_some(),
        "first Enter on bypass must ask confirmation"
    );
    assert!(receiver.try_recv().is_err());
    handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut ui,
        &backend,
    )?;
    assert!(ui.modal.is_none());
    assert!(matches!(
        receiver.try_recv()?,
        Command::Submit(cmd) if cmd == "/permissions bypass confirm"
    ));
    Ok(())
}

#[test]
fn shift_tab_does_not_widen_unknown_policy_and_cycles_known_presets(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::{backend::Command, keys::handle_key, ui::Ui};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (backend, receiver, _ready) = crate::test_support::backend();
    let mut ui = Ui::new(false);
    ui.launch.readiness = crate::launch::Readiness::Ready;
    ui.session.edit().prompt_ready = true;

    // Unknown/unloaded policy must not guess or widen to maintainer.
    ui.permissions.edit().policy = None;
    handle_key(
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        &mut ui,
        &backend,
    )?;
    assert!(
        receiver.try_recv().is_err(),
        "unknown policy must not submit /permissions"
    );
    assert!(ui.status.contains("/permissions"));

    // Known presets cycle safely: inspect -> author -> maintainer -> inspect, bypass -> maintainer.
    for (policy, bypass, expected) in [
        (
            "Preset: default | effective: inspect",
            false,
            "/permissions author",
        ),
        (
            "Preset: default | effective: author",
            false,
            "/permissions maintainer",
        ),
        (
            "Preset: default | effective: maintainer",
            false,
            "/permissions inspect",
        ),
        (
            "Preset: default | effective: maintainer",
            true,
            "/permissions maintainer",
        ),
    ] {
        ui.permissions.edit().policy = Some(policy.into());
        ui.permissions.edit().bypass_permissions = bypass;
        handle_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &mut ui,
            &backend,
        )?;
        assert!(matches!(
            receiver.try_recv()?,
            Command::Submit(cmd) if cmd == expected
        ));
    }
    Ok(())
}
