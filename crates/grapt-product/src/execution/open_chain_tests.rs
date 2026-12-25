//! Already-promoted input must attach to an execution even with no free reader.
use super::*;
use crate::application::test_readers::HeldReaders;

#[tokio::test]
async fn reader_saturation_during_open_chain_does_not_skip_the_promoted_input(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store =
        grapt_store::EventStore::open(&root.path().join("events.sqlite3"), "chain-pressure")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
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
    let roots = crate::instructions::InstructionRoots::discover(
        &location,
        &runtime.governance.plugins,
        agent.as_str(),
    )
    .await?;
    let input: MessageId = "msg_reader_pressure".parse()?;
    let execution = ExecutionId::new("exe_reader_pressure").ok_or("execution")?;
    let (started, _ack) = crate::execution_started::Started::channel();
    let _custody = runtime
        .principals
        .register(
            session.clone(),
            principal,
            agent,
            roots,
            super::principals::PromptRegistration {
                started,
                execution: execution.clone(),
                observed: Arc::default(),
                workspace: wake_custody::workspace_key(root.path())?,
                input: input.clone(),
                external_notice: None,
                inherited_spend: None,
                cached_catalog: None,
            },
        )
        .map_err(ExecutionRefusal::reason)?;
    crate::continuation::promote_test_input(&app.inbox_gateway(), &session, &input, "continue")?;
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

    let events = app.on_writer(move |inbox| {
        grapt_session::execution::read(inbox.store().connection(), &session, &execution)
    })??;
    assert_eq!(events.len(), 1, "promoted input did not open an execution");
    assert!(events[0].outcome.is_none());
    Ok(())
}

#[test]
fn rollback_requires_an_unwatched_idle_unchanged_session() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::application::session_title;
    use crate::session_deletion::delete_session;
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
        "initial",
    )?;
    let session = app.create_session_record(&seed)?;
    let rollback = || delete_session(&app, session.clone(), true);
    let windows = app.hub.windows();
    let claim = windows.attach(&session).ok_or("window")?;
    assert!(rollback().is_err());
    drop(claim);
    {
        let _guard = windows.reserve_unwatched(&session).ok_or("reservation")?;
        assert!(windows.attach(&session).is_none());
    }
    let executor = app
        .executor
        .executor_for_test()
        .and_then(|e| e.downcast_ref::<LiveExecutor>())
        .ok_or("executor")?;
    {
        let _active = executor.active.register(
            session.clone(),
            ExecutionId::new("exe_rollback").ok_or("execution")?,
            4,
        )?;
        let (_preparing, cancelled) = executor.active.prepare(session.clone());
        assert!(rollback().is_err());
        assert!(!*cancelled.borrow());
        assert!(app.get_record(&session).is_ok());
    }
    session_title::manual(
        &app,
        session.clone(),
        serde_json::from_value(serde_json::json!({"title":"claimed"}))?,
    )
    .map_err(|error| format!("{error:?}"))?;
    assert!(rollback().is_err());
    assert!(app.get_record(&session).is_ok());
    delete_session(&app, session, false).map_err(|error| format!("{error:?}"))?;
    let fresh = app.create_session_record(&seed)?;
    delete_session(&app, fresh.clone(), true).map_err(|error| format!("{error:?}"))?;
    assert!(app.get_record(&fresh).is_err());
    Ok(())
}
