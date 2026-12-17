//! A restored session's permission route after a restart, through the route
//! and the session snapshot a client attaches with.
use super::*;
use grapt_api::wire::SessionSnapshotApplicationPort;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The open requests one session snapshot carries.
const SNAPSHOT_ROWS: usize = 128;

fn open(
    root: &std::path::Path,
) -> Result<
    (
        std::sync::Arc<ServerApplication>,
        crate::prompt_driver::PromptDriver,
    ),
    Box<dyn std::error::Error>,
> {
    let store = grapt_store::EventStore::open(&root.join("restart.sqlite3"), "restart-fixture")?;
    Ok(crate::application::test_provider::open_in_mode(
        root,
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
        crate::assembly::Mode::Persistent {
            external_host: true,
        },
    )?)
}

#[tokio::test]
async fn a_restored_session_takes_asks_up_to_what_its_snapshot_carries() -> TestResult {
    let root = tempfile::tempdir()?;
    let session = {
        let (app, _driver) = open(root.path())?;
        app.create_session_record(&grapt_session::SessionSeed::new(
            app.catalog_snapshot().project.clone(),
            root.path().to_str().ok_or("workspace path")?.to_owned(),
            "restored",
        )?)?
    };
    // A new process: the session is restored and nothing has acted on it.
    let (app, _driver) = open(root.path())?;
    let principal = crate::host_control::tests::register_host(root.path(), &app)?;
    let wire = WireId::parse(session.as_str().to_owned()).ok_or("session")?;
    let ask = |index: usize| {
        serde_json::from_value::<PermissionCreateRequestDto>(json!({
            "id": format!("per_restart_{index}"),
            "action": "restart_fixture_ask",
            "resources": [format!("resource-{index}")],
        }))
    };
    for index in 0..SNAPSHOT_ROWS {
        let created = create(&app, principal.clone(), wire.clone(), ask(index)?)
            .await
            .map_err(|error| format!("ask {index} was refused: {error:?}"))?;
        assert_eq!(serde_json::to_value(created)?["data"]["effect"], "ask");
    }
    let retry = create(&app, principal.clone(), wire.clone(), ask(0)?)
        .await
        .map_err(|error| format!("exact retry at capacity: {error:?}"))?;
    assert_eq!(serde_json::to_value(retry)?["data"]["effect"], "ask");
    let refused = create(&app, principal.clone(), wire.clone(), ask(usize::MAX)?).await;
    assert!(
        matches!(refused, Err(PermissionApplicationError::InvalidRequest(_))),
        "the ask past the snapshot bound: {refused:?}"
    );
    let snapshot = app
        .session_snapshot(principal, wire)
        .await
        .map_err(|error| format!("the snapshot refused: {error:?}"))?;
    let permissions = &serde_json::to_value(snapshot)?["permissions"];
    assert_eq!(permissions.as_array().map(Vec::len), Some(SNAPSHOT_ROWS));
    Ok(())
}
