//! Setting and MCP steps answered after a selection round trip change
//! nothing in the Session shown.
use super::*;
use crate::preset::Preset;
use crate::transport::WireResponse;
use grapt_api::wire::McpContentRequestDto;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Leave for `away`, then come back to `back`: a new selection of the same
/// Session.
fn round_trip<C: Connection>(
    client: &mut Client<C>,
    away: &SessionWireId,
    back: &SessionWireId,
) -> Result<(), ClientError> {
    client.select(away)?;
    client.select(back)
}

fn next(accepted: Result<Accepted, ClientError>) -> Result<PreparedCall, String> {
    match accepted {
        Ok(Accepted::Next(call)) => Ok(call),
        other => Err(format!("expected a step to send: {other:?}")),
    }
}

#[test]
fn a_model_or_preset_confirmed_after_a_round_trip_is_not_applied() -> TestResult {
    let mut client = super::client();
    let away = client.create_session()?;
    let back = client.create_session()?;
    let row = client
        .models()
        .iter()
        .find(|row| row.enabled)
        .cloned()
        .ok_or("an enabled model")?;
    let model = next(client.prepare_model(&row))?;
    let preset = client.prepare_permission_preset(Some(Preset::Inspect))?;
    assert!(model.writes() && preset.writes());
    let model_answer = client.connection.call(&model.request);
    let preset_answer = client.connection.call(&preset.request);
    round_trip(&mut client, &away, &back)?;
    let shown = (client.model().cloned(), client.preset_line());
    assert!(client.accept(model, model_answer).is_err());
    assert!(client.accept(preset, preset_answer).is_err());
    assert_eq!((client.model().cloned(), client.preset_line()), shown);
    Ok(())
}

#[test]
fn a_sandbox_preview_arms_consent_only_in_the_selection_it_was_read_in() -> TestResult {
    let mut client = super::client();
    let away = client.create_session()?;
    let back = client.create_session()?;
    let preview = || -> Result<WireResponse, serde_json::Error> {
        Ok(WireResponse {
            status: 200,
            body: serde_json::to_vec(&serde_json::json!({"data": {
                "missing": true, "path": "/work/project-a/.git/config.worktree", "text": ""
            }}))?,
        })
    };
    let read = client.prepare_sandbox_worktree_config_preview()?;
    assert!(!read.writes());
    round_trip(&mut client, &away, &back)?;
    assert!(client.accept(read, Ok(preview()?)).is_err());
    assert!(client.prepare_sandbox_worktree_config_create().is_err());
    let read = client.prepare_sandbox_worktree_config_preview()?;
    assert!(client.accept(read, Ok(preview()?)).is_ok());
    round_trip(&mut client, &away, &back)?;
    assert!(client.prepare_sandbox_worktree_config_create().is_err());
    let read = client.prepare_sandbox_worktree_config_preview()?;
    assert!(client.accept(read, Ok(preview()?)).is_ok());
    assert!(client.prepare_sandbox_worktree_config_create()?.writes());
    Ok(())
}

/// A resource read may keep a watch on a subscribable resource, as a pin
/// does: both are writes. A resource list is a read.
#[test]
fn an_mcp_resource_read_or_pin_is_a_write() -> TestResult {
    let mut client = super::client();
    client.create_session()?;
    let request =
        |action: serde_json::Value| serde_json::from_value::<McpContentRequestDto>(action);
    let pin = request(serde_json::json!({"action":"pin_resource","uri":"docs://a","pinned":true}))?;
    let read = request(serde_json::json!({"action":"read_resource","uri":"docs://a"}))?;
    assert!(client.prepare_mcp_content("book", &pin)?.writes());
    assert!(client.prepare_mcp_content("book", &read)?.writes());
    assert!(!client
        .prepare_mcp_content("book", &McpContentRequestDto::Resources {})?
        .writes());
    Ok(())
}

/// A grant list read before a round trip never replaces the one read since.
#[test]
fn a_grant_list_answered_after_a_round_trip_is_not_recorded() -> TestResult {
    let mut client = super::client();
    let away = client.create_session()?;
    let back = client.create_session()?;
    let stale = client.prepare_grants_refresh()?;
    round_trip(&mut client, &away, &back)?;
    let fresh = client.prepare_grants_refresh()?;
    let unavailable = WireResponse {
        status: 503,
        body: Vec::new(),
    };
    client.accept(fresh, Ok(unavailable))?;
    let Err(before) = client.sandbox_grants() else {
        panic!("an unavailable grant list was reported as readable");
    };
    assert!(matches!(
        before.as_ref(),
        GrantError::Client(ClientError::Status { status: 503, .. })
    ));
    assert!(
        std::error::Error::source(before.as_ref()).is_some_and(|source| source.is::<ClientError>())
    );
    let empty = WireResponse {
        status: 200,
        body: br#"{"data":[]}"#.to_vec(),
    };
    assert!(client.accept(stale, Ok(empty)).is_err());
    let Err(after) = client.sandbox_grants() else {
        panic!("the fresh read was overwritten");
    };
    assert!(
        std::sync::Arc::ptr_eq(&before, &after),
        "the fresh read stands"
    );
    Ok(())
}

/// A confirmed selection is shown, not the older policy, until its
/// effective policy is read back.
#[test]
fn a_confirmed_preset_is_shown_until_its_policy_is_read_back() -> TestResult {
    let mut client = super::client();
    client.create_session()?;
    let select = client.prepare_permission_preset(Some(Preset::Inspect))?;
    let answer = client.connection.call(&select.request);
    client.accept(select, answer)?;
    let shown = client.preset_line().ok_or("a preset line")?;
    assert!(shown.contains("inspect selected"), "{shown}");
    let read = client.prepare_permission_preset(None)?;
    let answer = client.connection.call(&read.request);
    client.accept(read, answer)?;
    let shown = client.preset_line().ok_or("a preset line")?;
    assert!(!shown.contains("not read back"), "{shown}");
    Ok(())
}
