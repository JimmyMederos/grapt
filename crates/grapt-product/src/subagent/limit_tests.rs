//! What a helper past its time limit is said to have been stopped by.
use super::*;
use grapt_session::execution::{Change, InterruptionReason};
use grapt_types::{DeterministicAuthorities, ExecutionId, InterruptionSource};
use std::time::Duration;

const BUDGET: Duration = Duration::from_millis(500);

struct Fixture {
    _root: tempfile::TempDir,
    app: Arc<ServerApplication>,
    _driver: crate::prompt_driver::PromptDriver,
    parent: SessionId,
    child: SessionId,
    execution: ExecutionId,
}

/// A child whose execution has started, with nothing running it.
fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (app, driver) = crate::application::test_provider::open(
        root.path(),
        grapt_store::EventStore::open_in_memory()?,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = |title: &str| -> Result<SessionId, Box<dyn std::error::Error>> {
        Ok(app.create_session_record(&grapt_session::SessionSeed::new(
            app.catalog_snapshot().project.clone(),
            root.path().to_str().ok_or("fixture path")?.to_owned(),
            title,
        )?)?)
    };
    let (parent, child) = (session("parent")?, session("child")?);
    let execution = app.mint_execution()?;
    let fixture = Fixture {
        _root: root,
        app,
        _driver: driver,
        parent,
        child,
        execution,
    };
    fixture.record(Change::Start)?;
    Ok(fixture)
}

impl Fixture {
    fn record(&self, change: Change) -> Result<(), Box<dyn std::error::Error>> {
        let (clock, ids) = (Arc::clone(&self.app.clock), Arc::clone(&self.app.ids));
        let (child, execution) = (self.child.clone(), self.execution.clone());
        self.app.on_writer(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*clock, &*ids);
            change
                .record(inbox.store_mut(), &authorities, &child, &execution)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })??;
        Ok(())
    }

    async fn wait(&self) -> Result<String, ChildOutcome> {
        let (_cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
        let execution = self.execution.clone();
        settled_answer(
            &self.app,
            &self.parent,
            &self.child,
            execution,
            BUDGET,
            &cancellation,
        )
        .await
    }
}

/// A child that takes the stop and never settles, or that had yet to start at
/// the deadline and refused it: giving up on either leaves the time limit as
/// the cause, because no user interrupted it.
#[tokio::test(start_paused = true)]
async fn giving_up_on_a_child_past_its_limit_blames_no_user(
) -> Result<(), Box<dyn std::error::Error>> {
    for starts_after in [Duration::ZERO, BUDGET + TIME_LIMIT_GRACE / 2] {
        let fixture = fixture()?;
        let active = fixture.app.executor.active_registry();
        let start = async {
            tokio::time::sleep(starts_after).await;
            active.register(fixture.child.clone(), fixture.execution.clone(), 4)
        };
        let began = tokio::time::Instant::now();
        let (run, outcome) = tokio::join!(start, fixture.wait());
        let _run = run?;
        assert!(began.elapsed() >= BUDGET + TIME_LIMIT_GRACE);
        assert!(
            matches!(&outcome, Err(ChildOutcome::Budget(reason)) if reason.contains("time limit of 0.5 seconds")),
            "{outcome:?}"
        );
        let source = active.interruption_source(&fixture.child);
        assert_eq!(source, InterruptionSource::TimeLimit);
    }
    Ok(())
}

/// A user who stopped the child before its limit passed is who stopped it.
#[tokio::test(start_paused = true)]
async fn a_user_who_stopped_the_child_first_is_named_and_not_its_limit(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = fixture()?;
    let active = fixture.app.executor.active_registry();
    let _run = active.register(fixture.child.clone(), fixture.execution.clone(), 4)?;
    active.cancel_for_user(&fixture.child);
    let outcome = fixture.wait().await;
    assert!(
        matches!(outcome, Err(ChildOutcome::Cancelled(_))),
        "{outcome:?}"
    );
    let source = active.interruption_source(&fixture.child);
    assert_eq!(source, InterruptionSource::User);
    Ok(())
}

/// What the child recorded decides, not what the wait asked for.
#[tokio::test]
async fn a_settled_childs_own_record_names_what_stopped_it(
) -> Result<(), Box<dyn std::error::Error>> {
    for (reason, limited) in [
        (InterruptionReason::TimeLimit, true),
        (InterruptionReason::User, false),
    ] {
        let fixture = fixture()?;
        fixture.record(Change::Interrupted(reason))?;
        let outcome = fixture.wait().await;
        let as_recorded = match &outcome {
            Err(ChildOutcome::Budget(_)) => limited,
            Err(ChildOutcome::Cancelled(_)) => !limited,
            Ok(_) | Err(ChildOutcome::Answered(_) | ChildOutcome::Failed(_)) => false,
        };
        assert!(as_recorded, "{outcome:?}");
    }
    Ok(())
}
