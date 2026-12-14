use super::*;
use crate::application::test_readers::HeldReaders;
use grapt_session::execution::Change;
use grapt_types::{DeterministicAuthorities, ProjectId};
use std::{future::Future as _, time::Duration};

#[tokio::test]
async fn waiting_tools_read_committed_state_while_wal_readers_are_held(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("wait.sqlite3"), "wait-fixture")?;
    let pool = store.read_pool()?.ok_or("reader pool")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let child = app.create_session_record(&grapt_session::SessionSeed::new(
        ProjectId::new("prj_wait").ok_or("project")?,
        root.path().to_str().ok_or("fixture path")?.to_owned(),
        "waiting tool fixture",
    )?)?;
    let execution = app.mint_execution()?;
    {
        let (clock, ids) = (Arc::clone(&app.clock), Arc::clone(&app.ids));
        let (child, execution) = (child.clone(), execution.clone());
        app.on_writer(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*clock, &*ids);
            Change::Start
                .record(inbox.store_mut(), &authorities, &child, &execution)
                .map_err(|error| error.to_string())?;
            Change::Succeeded
                .record(inbox.store_mut(), &authorities, &child, &execution)
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(())
        })??;
    }
    let seam = crate::application::tool_seam::ChildSeam::default();
    seam.bind_application(Arc::downgrade(&app))
        .map_err(|_| "seam already set")?;
    let (_cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
    let _held = HeldReaders::new(pool)?;
    let limit = ObservationLimit::new(
        tokio::time::Instant::now() + Duration::from_secs(2),
        &cancellation,
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        settled_execution(&app, &child, &execution, &limit),
    )
    .await??;
    assert!(
        matches!(result, Observation::Ready(true)),
        "the child's committed terminal must remain readable"
    );
    let wait = crate::tools::agent_wait::run(&seam, &child, 1000, &cancellation);
    let result: serde_json::Value =
        serde_json::from_slice(&tokio::time::timeout(Duration::from_secs(3), wait).await??)?;
    assert_eq!(result["timed_out"], true);
    Ok(())
}

#[tokio::test]
async fn an_initial_child_preserves_context_capacity_before_its_first_step(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        grapt_store::EventStore::open(&root.path().join("child.sqlite3"), "child-fixture")?,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let child = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("fixture path")?.to_owned(),
        "child fixture",
    )?)?;
    let (owner, execution) = (child.clone(), app.mint_execution()?);
    let (event, input) = (app.mint_event()?, "msg_wait_context".parse()?);
    let (clock, ids) = (Arc::clone(&app.clock), Arc::clone(&app.ids));
    let failure = grapt_session::execution::Failure::ContextCapacity;
    let expected = failure.public().message;
    let admitted_seq = app.on_writer(move |inbox| {
        let outcome = inbox
            .admit(grapt_session::inbox::AdmitRequest {
                event_id: &event,
                session: &owner,
                input: &input,
                text: "child task",
                delivery: grapt_types::DeliveryMode::Queue,
                resume: true,
                created_ms: clock.now().as_millis(),
            })
            .map_err(|error| error.to_string())?;
        let grapt_session::inbox::AdmitOutcome::Admitted { seq, .. } = outcome else {
            return Err("child fixture did not admit a new input".into());
        };
        let authorities = DeterministicAuthorities::new(&*clock, &*ids);
        Change::Start
            .record(inbox.store_mut(), &authorities, &owner, &execution)
            .map_err(|error| error.to_string())?;
        Change::Failed(failure)
            .record(inbox.store_mut(), &authorities, &owner, &execution)
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(seq)
    })??;
    assert!(matches!(
        child_output(&app, &child, admitted_seq, SubagentMode::Foreground),
        Err(ChildOutcome::Failed(message)) if message == expected
    ));
    Ok(())
}

#[tokio::test]
async fn foreground_observation_stops_under_writer_pressure(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        grapt_store::EventStore::open_in_memory()?,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let child = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("fixture path")?.to_owned(),
        "foreground fixture",
    )?)?;
    let execution = app.mint_execution()?;
    let (ready, acquired) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let holder = tokio::task::spawn_blocking({
        let app = Arc::clone(&app);
        move || {
            app.on_writer(move |_held| {
                let _ = ready.send(());
                released.blocking_recv()
            })
        }
    });
    acquired.await?;
    let (cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
    let limit = ObservationLimit::new(
        tokio::time::Instant::now() + Duration::from_millis(100),
        &cancellation,
    );
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        settled_execution(&app, &child, &execution, &limit),
    )
    .await??;
    assert!(matches!(result, Observation::Stopped(Stop::Deadline)));

    let limit = ObservationLimit::new(
        tokio::time::Instant::now() + Duration::from_secs(30),
        &cancellation,
    );
    let mut observation = Box::pin(settled_execution(&app, &child, &execution, &limit));
    std::future::poll_fn(|cx| {
        assert!(observation.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    cancel.send_replace(Some(grapt_types::InterruptionSource::User));
    let result = tokio::time::timeout(Duration::from_secs(3), observation).await??;
    assert!(matches!(
        result,
        Observation::Stopped(Stop::Cancelled(Some(grapt_types::InterruptionSource::User)))
    ));
    release.send(()).map_err(|()| "release writer")?;
    holder.await???;
    Ok(())
}
