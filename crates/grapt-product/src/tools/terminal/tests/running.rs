//! A live terminal keeps its own Session busy, and no other, until it exits.
use super::*;
use crate::execution::LiveExecutor;
use crate::session_deletion::delete_session;
use grapt_api::wire::SessionLookupApplicationError;

#[tokio::test(flavor = "multi_thread")]
async fn a_live_terminal_holds_only_its_session_and_only_until_it_exits(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        grapt_store::EventStore::open_in_memory()?,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let seed = grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace")?,
        "terminals",
    )?;
    let (one, two) = (
        app.create_session_record(&seed)?,
        app.create_session_record(&seed)?,
    );
    let terminals = app
        .executor
        .executor_for_test()
        .and_then(|executor| executor.downcast_ref::<LiveExecutor>())
        .ok_or("executor")?
        .terminals();
    let start = |session: SessionId, id: &'static str| {
        let (root, terminals) = (root.path(), Arc::clone(&terminals));
        async move {
            let command = format!("until [ -e {id} ]; do sleep 0.05; done");
            let (id, spec) = (operation(id)?, spec(root, &command, false)?);
            let started = terminals.exec(&session, id.clone(), spec).await;
            started.map_err(failure)?.1.captured();
            terminals
                .live_entry(&session, &id)
                .ok_or("no terminal".to_owned())
        }
    };
    let delete = |session: &SessionId, if_unmodified| {
        tokio::task::block_in_place(|| delete_session(&app, session.clone(), if_unmodified))
            .map_err(|error| match error {
                SessionLookupApplicationError::InvalidRequest(refused) => {
                    serde_json::to_string(&refused).unwrap_or_default()
                }
                other => format!("{other:?}"),
            })
    };

    let _first = start(one.clone(), "op_first").await?;
    assert!(app.executor.command_running(&one) && !app.executor.command_running(&two));
    let second = start(two.clone(), "op_second").await?;
    let refused = delete(&one, true)
        .err()
        .ok_or("a live command was erased")?;
    assert!(refused.contains("a command is still running"), "{refused}");

    // Nobody polls the terminal: its process ending is enough.
    std::fs::write(root.path().join("op_first"), "")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while app.executor.command_running(&one) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    delete(&one, false)?;
    assert!(app.executor.command_running(&two));

    // A requested deletion stops the command and waits for its process.
    delete(&two, false)?;
    assert!(lock(&second.observation).exit.is_some());
    assert!(!app.executor.command_running(&two));
    Ok(())
}
