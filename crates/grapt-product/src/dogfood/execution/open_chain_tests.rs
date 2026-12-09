//! Already-promoted input must attach to an execution even with no free reader.
use super::*;
use crate::dogfood::test_readers::HeldReaders;

#[tokio::test]
async fn reader_saturation_during_open_chain_does_not_skip_the_promoted_input(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store =
        grapt_store::EventStore::open(&root.path().join("events.sqlite3"), "chain-pressure")?;
    let (app, _driver) = crate::dogfood::test_provider::open(
        root.path(),
        store,
        &crate::dogfood::production::tests::projection_target()?,
        crate::dogfood::event_hub()?,
        crate::dogfood::plugins::PluginRuntime::empty(),
    )?;
    let seed = grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?,
        "reader pressure",
    )?
    .with_agent("default")?;
    let session = app.create_session_record(&seed)?;

    let service = crate::compose_host::product_service(
        &crate::compose_host::host_limits()?,
        &crate::input::Credential {
            username: "fixture".into(),
            secret: "secret".into(),
        },
        grapt_types::service::ProcessId::new(std::process::id()).ok_or("process")?,
        &crate::input::read_config(&root.path().join("service.conf"), "fixture")?,
        None,
    )?;
    let principal = service
        .authenticate_credential(&grapt_api::PresentedCredential::new(
            "Basic Zml4dHVyZTpzZWNyZXQ=",
        ))
        .map_err(|error| format!("fixture authentication failed: {error:?}"))?;
    let executor = app
        .executor
        .executor_for_test()
        .and_then(|executor| executor.downcast_ref::<LiveExecutor>())
        .ok_or("live executor missing")?;
    let runtime = &executor.location;
    let agent = AgentId::new("default").ok_or("agent")?;
    let location = runtime.resolved(&session).await?;
    let roots = crate::dogfood::instructions::InstructionRoots::discover(
        &location,
        &runtime.plugins,
        agent.as_str(),
    )
    .await?;
    let input: MessageId = "msg_reader_pressure".parse()?;
    let execution = ExecutionId::new("exe_reader_pressure").ok_or("execution")?;
    let (started, _ack) = crate::dogfood::execution_started::Started::channel();
    let _custody = runtime
        .principals
        .register(
            session.clone(),
            principal,
            agent,
            roots,
            (
                started,
                execution.clone(),
                Arc::default(),
                wake_custody::workspace_key(root.path())?,
                input.clone(),
                None,
                None,
            ),
        )
        .map_err(ExecutionRefusal::reason)?;
    crate::dogfood::continuation::promote_test_input(
        &app.inbox_gateway(),
        &session,
        &input,
        "continue",
    )?;
    let (promoted_session, promoted_input) = (session.clone(), input.clone());
    let cursor = app
        .on_writer(move |inbox| inbox.promoted_cursor(&promoted_session, &promoted_input))??
        .ok_or("durable promotion")?;
    let pool = app
        .on_writer(|inbox| inbox.store().read_pool())??
        .ok_or("reader pool")?;
    let held = HeldReaders::new(pool)?;
    let promoted = Promotion {
        input: grapt_types::PendingInputId::new(input.clone()),
        delivery: grapt_types::DeliveryMode::Queue,
    };
    let _chain = runtime
        .open_chain(
            &session,
            &promoted,
            HistoryCursor::new(cursor),
            app.inbox_gateway(),
        )
        .await?;
    drop(held);

    let (read_session, read_execution) = (session.clone(), execution.clone());
    let events = app.on_writer(move |inbox| {
        grapt_session::execution::read(inbox.store().connection(), &read_session, &read_execution)
    })??;
    assert_eq!(events.len(), 1, "promoted input did not open an execution");
    assert!(events[0].outcome.is_none());
    Ok(())
}
