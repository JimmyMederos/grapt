use super::*;
use crate::backend_result::ExecutionFailure;
use crate::background_child::BackgroundChild;
use grapt_session::subagent::{OperationStatus, SubagentCancelReason, SubagentTerminal};

struct Fixture {
    app: Arc<ServerApplication>,
    child: SessionId,
    parent: SessionId,
    _driver: crate::prompt_driver::PromptDriver,
    _root: Dir,
}

impl Fixture {
    fn new(mode: SubagentMode) -> Result<Self, Box<dyn std::error::Error>> {
        Self::with_store(
            fixture_root()?,
            grapt_store::EventStore::open_in_memory()?,
            mode,
        )
    }

    fn with_store(
        root: Dir,
        store: grapt_store::EventStore,
        mode: SubagentMode,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (app, driver) = crate::application::test_provider::open(
            &root.0,
            store,
            &target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?;
        let directory = root.0.to_str().ok_or("fixture path encoding")?;
        let parent = a_parent(&app, directory)?;
        let agent = AgentId::new("agt_live_headless1").ok_or("agent")?;
        let child = admit_with_options(
            &app,
            &parent,
            &agent,
            "background settlement fixture",
            None,
            &ChildOptions::new(mode),
        )?
        .session;
        Ok(Self {
            app,
            child,
            parent,
            _driver: driver,
            _root: root,
        })
    }

    fn status(&self) -> Result<OperationStatus, String> {
        let child = self.child.clone();
        self.app
            .on_writer(move |inbox| {
                subagent_service::child_operation_on(inbox.store(), &child)
                    .map_err(|error| error.to_string())
            })??
            .map(|(_, status)| status)
            .ok_or("missing child".into())
    }
}

fn wait_seam(fixture: &Fixture) -> Result<crate::application::tool_seam::ChildSeam, String> {
    let seam = crate::application::tool_seam::ChildSeam::new();
    seam.bind_application(Arc::downgrade(&fixture.app))
        .map_err(|_| "fixture child seam was bound twice")?;
    Ok(seam)
}

#[tokio::test]
async fn a_wait_ignores_unrelated_advice_and_wakes_for_a_durable_child_result() -> TestResult {
    use std::future::Future as _;
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let (_child_cancel, receiver) = tokio::sync::watch::channel(false);
    let guard = BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        1,
        receiver,
    )?
    .ok_or("missing custody")?;
    let seam = wait_seam(&fixture)?;
    let (_cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
    let mut wait = Box::pin(crate::tools::agent_wait::run(
        &seam,
        &fixture.parent,
        60000,
        &cancellation,
    ));
    std::future::poll_fn(|cx| {
        assert!(wait.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    fixture.app.coordination.notify_activity();
    std::future::poll_fn(|cx| {
        assert!(
            wait.as_mut().poll(cx).is_pending(),
            "unrelated activity fabricated mail"
        );
        std::task::Poll::Ready(())
    })
    .await;
    drop(guard);
    let result: serde_json::Value = serde_json::from_slice(&wait.await?)?;
    assert_eq!(result["timed_out"], false);
    assert_eq!(result["message"], "Wait completed.");
    assert_eq!(fixture.app.coordination.agent_activity.receiver_count(), 0);
    Ok(())
}

#[tokio::test]
async fn a_result_that_precedes_wait_subscription_is_not_missed() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let (_child_cancel, receiver) = tokio::sync::watch::channel(false);
    let guard = BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        1,
        receiver,
    )?
    .ok_or("missing custody")?;
    drop(guard);
    let seam = wait_seam(&fixture)?;
    let (_cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
    let result = crate::tools::agent_wait::run(&seam, &fixture.parent, 1000, &cancellation).await?;
    let result: serde_json::Value = serde_json::from_slice(&result)?;
    assert_eq!(result["timed_out"], false);
    Ok(())
}

#[tokio::test]
async fn a_wait_times_out_or_cancels_without_retaining_a_subscription() -> TestResult {
    use std::future::Future as _;
    let fixture = Fixture::new(SubagentMode::Background)?;
    let seam = wait_seam(&fixture)?;
    let (cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
    let result = crate::tools::agent_wait::run(&seam, &fixture.parent, 1000, &cancellation).await?;
    let result: serde_json::Value = serde_json::from_slice(&result)?;
    assert_eq!(result["timed_out"], true);
    let mut wait = Box::pin(crate::tools::agent_wait::run(
        &seam,
        &fixture.parent,
        60000,
        &cancellation,
    ));
    std::future::poll_fn(|cx| {
        assert!(wait.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    cancel.send_replace(Some(grapt_types::InterruptionSource::User));
    assert!(wait.await.is_err());
    assert_eq!(fixture.app.coordination.agent_activity.receiver_count(), 0);
    Ok(())
}

#[test]
fn a_wait_stopped_behind_the_writer_cannot_publish_mail_after_returning() -> TestResult {
    use grapt_session::inbox::operation_mail::OperationMailBatch;
    use std::{future::Future as _, time::Duration};

    for cancel_during_wait in [false, true] {
        let fixture = Fixture::new(SubagentMode::Background)?;
        claim_single_prompt(&fixture.app, &fixture.child)?;
        let (_child_cancel, receiver) = tokio::sync::watch::channel(false);
        drop(
            BackgroundChild::for_prompt(
                crate::prompt_submission::background_host(&fixture.app),
                &fixture.child,
                1,
                receiver,
            )?
            .ok_or("custody")?,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let (ready, acquired) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let app = Arc::clone(&fixture.app);
            let holder = tokio::task::spawn_blocking(move || {
                app.on_writer(move |_held| {
                    let _ = ready.send(());
                    released.blocking_recv()
                })
            });
            acquired.await?;
            let seam = wait_seam(&fixture)?;
            let (cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
            let mut wait = Box::pin(crate::tools::agent_wait::run(
                &seam,
                &fixture.parent,
                1000,
                &cancellation,
            ));
            std::future::poll_fn(|cx| {
                assert!(wait.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            if cancel_during_wait {
                cancel.send_replace(Some(grapt_types::InterruptionSource::User));
            }
            let result = tokio::time::timeout(Duration::from_secs(3), wait).await?;
            if cancel_during_wait {
                assert_eq!(
                    result.as_deref().map_err(ToString::to_string),
                    Err("agent wait cancelled".to_owned())
                );
            } else {
                let result: serde_json::Value = serde_json::from_slice(&result?)?;
                assert_eq!(result["timed_out"], true);
            }
            release.send(()).map_err(|()| "release writer")?;
            holder.await???;
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        drop(runtime); // Join every blocking job before looking for a late write.
        let parent = fixture.parent.clone();
        assert!(!fixture.app.on_writer(move |held| {
            OperationMailBatch::has_unpresented_results(held.store(), &parent)
        })??);
    }
    Ok(())
}

#[test]
fn dropping_a_wait_during_sqlite_write_admission_leaves_no_durable_mail() -> TestResult {
    use grapt_session::inbox::operation_mail::OperationMailBatch;
    use grapt_types::timing::{TimingObserver, TimingSample};

    #[derive(Debug, Default)]
    struct BeginWitness(tokio::sync::Notify);

    impl TimingObserver for BeginWitness {
        fn now(&self) -> grapt_types::Timestamp {
            self.0.notify_one();
            grapt_types::Timestamp::from_millis(0)
        }

        fn record(&self, _: TimingSample) {}
    }

    let (fixture, path) = settled_mail_on_disk()?;
    let owner = fixture
        .app
        .on_writer(|inbox| inbox.store().owner().clone())?;
    let mut competitor = grapt_store::EventStore::open_as(&path, "mail-fixture", &owner)?;
    let began = Arc::new(BeginWitness::default());
    let observer = began.clone();
    fixture
        .app
        .on_writer(move |inbox| inbox.store_mut().install_timing_observer(observer))?;

    let lock = competitor.governed_transaction()?;
    drop_wait_at(&fixture, &began.0, || {
        drop(lock);
        Ok(())
    })?;
    let parent = fixture.parent.clone();
    assert!(!fixture.app.on_writer(move |held| {
        OperationMailBatch::has_unpresented_results(held.store(), &parent)
    })??);
    Ok(())
}

#[test]
fn dropping_a_wait_during_commit_preparation_rolls_back_mail() -> TestResult {
    use grapt_store::commit_projection::{
        CommittedReadProjection, PreparedReadProjection, ProjectionConnection,
    };
    use grapt_store::event::EventKind;

    #[derive(Debug, Default)]
    struct DeliveryProjection {
        entered: tokio::sync::Notify,
        resume: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[derive(Debug)]
    struct Prepared;
    impl PreparedReadProjection for Prepared {
        fn publish(self: Box<Self>) {}
    }

    impl CommittedReadProjection for DeliveryProjection {
        fn affected(&self, kind: EventKind) -> bool {
            kind == EventKind::SessionInputAdmittedV1
        }

        fn prepare(&self, _: &ProjectionConnection) -> Box<dyn PreparedReadProjection> {
            let resume = self
                .resume
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(resume) = resume {
                self.entered.notify_one();
                let _ = resume.blocking_recv();
            }
            Box::new(Prepared)
        }
    }

    let (fixture, _) = settled_mail_on_disk()?;
    let projection = Arc::new(DeliveryProjection::default());
    let installed = projection.clone();
    let pool = fixture
        .app
        .on_writer(move |inbox| {
            inbox.store_mut().install_read_projection(installed);
            inbox.store().read_pool()
        })??
        .ok_or("independent read pool")?;
    let (release, resume) = tokio::sync::oneshot::channel();
    *projection
        .resume
        .lock()
        .map_err(|_| "projection gate poisoned")? = Some(resume);
    drop_wait_at(&fixture, &projection.entered, || {
        release
            .send(())
            .map_err(|()| "projection stopped before release".into())
    })?;

    let reader = pool.checkout()?;
    let pending: i64 = reader.store().connection().query_row(
        "SELECT COUNT(*) FROM session_operation_delivery_pending WHERE session_id = ?1",
        [fixture.parent.as_str()],
        |row| row.get(0),
    )?;
    reader.finish()?;
    assert_eq!(
        pending, 0,
        "the dropped wait published durable background mail"
    );
    Ok(())
}

fn settled_mail_on_disk() -> Result<(Fixture, std::path::PathBuf), Box<dyn std::error::Error>> {
    let root = fixture_root()?;
    let path = root.0.join("mail.sqlite3");
    let store = grapt_store::EventStore::open(&path, "mail-fixture")?;
    let fixture = Fixture::with_store(root, store, SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let (_child_cancel, receiver) = tokio::sync::watch::channel(false);
    drop(
        BackgroundChild::for_prompt(
            crate::prompt_submission::background_host(&fixture.app),
            &fixture.child,
            1,
            receiver,
        )?
        .ok_or("custody")?,
    );
    Ok((fixture, path))
}

fn drop_wait_at(
    fixture: &Fixture,
    reached: &tokio::sync::Notify,
    release: impl FnOnce() -> TestResult,
) -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let seam = wait_seam(fixture)?;
    let (_cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
    let mut wait = Box::pin(crate::tools::agent_wait::run(
        &seam,
        &fixture.parent,
        60_000,
        &cancellation,
    ));
    let observed = runtime.block_on(async {
        tokio::select! {
            () = reached.notified() => Ok(()),
            response = &mut wait => Err(format!("wait returned before reaching the gate: {response:?}")),
            () = tokio::time::sleep(std::time::Duration::from_secs(3)) => Err("wait never reached the gate".to_owned()),
        }
    });
    drop(wait);
    let released = release();
    drop(runtime); // Join the admitted worker before inspecting its durable effects.
    observed?;
    released
}

#[test]
fn background_custody_requires_a_running_admission() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    assert!(BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        1,
        receiver
    )
    .is_err());
    assert_eq!(fixture.status()?, OperationStatus::Admitted);
    Ok(())
}

#[test]
fn abandoned_background_custody_records_failure_without_leaving_live_work() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    let guard = BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        1,
        receiver,
    )?
    .ok_or("missing custody")?;
    drop(guard);
    assert!(
        matches!(fixture.status()?, OperationStatus::Terminal(SubagentTerminal::Failed { error })
        if error.contains("abandoned"))
    );
    Ok(())
}

#[test]
fn shutdown_records_cancellation_instead_of_process_loss() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let (cancel, receiver) = tokio::sync::watch::channel(false);
    let guard = BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        1,
        receiver,
    )?
    .ok_or("missing custody")?;
    cancel.send_replace(true);
    drop(guard);
    assert_eq!(
        fixture.status()?,
        OperationStatus::Terminal(SubagentTerminal::Cancelled(
            SubagentCancelReason::Interrupted
        ))
    );
    Ok(())
}

#[test]
fn published_execution_failure_is_preserved_after_custody_drops() -> TestResult {
    for late_interrupt in [false, true] {
        let fixture = Fixture::new(SubagentMode::Background)?;
        claim_single_prompt(&fixture.app, &fixture.child)?;
        let (cancel, receiver) = tokio::sync::watch::channel(false);
        let mut guard = BackgroundChild::for_prompt(
            crate::prompt_submission::background_host(&fixture.app),
            &fixture.child,
            1,
            receiver,
        )?
        .ok_or("missing custody")?;
        if late_interrupt {
            cancel.send_replace(true);
        }
        guard.finish(&Err(ExecutionFailure::Published("provider refused".into())))?;
        drop(guard);
        assert_eq!(
            fixture.status()?,
            OperationStatus::Terminal(SubagentTerminal::Failed {
                error: "provider refused".into(),
            })
        );
    }
    Ok(())
}

/// Admission can quote what it was asked for. No caller of the spawn reads a
/// workspace's key there, whatever its variable is called.
#[tokio::test]
async fn a_refused_spawn_is_returned_without_the_workspaces_key() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    let secret = std::env::var("CARGO_PKG_NAME")?;
    let principal =
        crate::undo_route::route_capacity_tests::host_principal(&fixture._root.0, &fixture.app)?;
    let task = crate::application::tool_seam::SpawnAgentTask {
        task_name: "refused".into(),
        message: "Go".into(),
        fork_turns: None,
        worktree: false,
        agent_type: AgentId::new(secret.clone()),
    };
    for (names, shown) in [(vec![], true), (vec!["CARGO_PKG_NAME".to_owned()], false)] {
        let refused = crate::subagent::tool_ops::run_spawn(
            Arc::clone(&fixture.app),
            &fixture.parent,
            &AgentId::new("agt_live_headless1").ok_or("agent")?,
            &principal,
            &ToolCallId::new("call_refused").ok_or("call")?,
            &task,
            &names,
        )
        .await
        .err()
        .ok_or("an unknown agent was spawned")?;
        for text in [refused.to_string(), format!("{refused:?}")] {
            assert_eq!(text.contains(&secret), shown, "{text}");
            assert_eq!(text.contains("[private]"), !shown, "{text}");
        }
    }
    Ok(())
}

#[test]
fn foreground_children_keep_their_tool_owned_settlement() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Foreground)?;
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    assert!(BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        1,
        receiver
    )?
    .is_none());
    assert_eq!(fixture.status()?, OperationStatus::Admitted);
    Ok(())
}

#[test]
fn interruption_of_an_admitted_child_prevents_its_prompt_from_starting() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    let context = interrupt_target_context(&fixture.app, &fixture.parent, &fixture.child)?;
    assert_eq!(context.status, OperationStatus::Admitted);
    assert_eq!(
        fixture.status()?,
        OperationStatus::Terminal(SubagentTerminal::Cancelled(
            SubagentCancelReason::Interrupted
        ))
    );
    assert!(claim_single_prompt(&fixture.app, &fixture.child).is_err());
    let repeated = interrupt_target_context(&fixture.app, &fixture.parent, &fixture.child)?;
    assert_eq!(repeated.status, fixture.status()?);
    Ok(())
}

#[test]
fn interruption_preserves_a_prompt_that_already_won_its_claim() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let context = interrupt_target_context(&fixture.app, &fixture.parent, &fixture.child)?;
    assert!(matches!(context.status, OperationStatus::Running(_)));
    assert_eq!(fixture.status()?, context.status);
    Ok(())
}

#[test]
fn another_parent_cannot_cancel_an_admitted_child() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    let foreign = "ses_foreign".parse::<SessionId>()?;
    assert!(interrupt_target_context(&fixture.app, &foreign, &fixture.child).is_err());
    assert_eq!(fixture.status()?, OperationStatus::Admitted);
    Ok(())
}

#[test]
fn successful_background_work_can_complete_without_a_text_answer() -> TestResult {
    use grapt_store::event::{
        session_message::AssistantMessageOpenedFact, session_step_ended::StepEndedFact,
    };
    use grapt_types::{
        ClockAuthority, EventId, MessageId, PhysicalAttemptId, ProviderCompletionDisposition,
        StepNumber,
    };

    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let step = StepNumber::new(1).ok_or("step")?;
    let (child, clock) = (fixture.child.clone(), Arc::clone(&fixture.app.clock));
    on_writer(&fixture.app, move |held| {
        let aggregate = grapt_store::AggregateId::Session(child.clone());
        let writer = held.store().fencing_token(&aggregate)?;
        let tx = held.store_mut().governed_transaction()?;
        grapt_store::session_message::record_opened(
            &tx,
            &child,
            &"evt_empty_child_opened".parse::<EventId>()?,
            writer,
            clock.now().as_millis(),
            &AssistantMessageOpenedFact::new(
                PhysicalAttemptId::new("pat_empty_child").ok_or("attempt")?,
                step,
                "msg_empty_child".parse::<MessageId>()?,
            ),
            &mut [],
        )?;
        grapt_store::step_ended::record(
            &tx,
            &child,
            &"evt_empty_child_ended".parse::<EventId>()?,
            writer,
            clock.now().as_millis(),
            &StepEndedFact::new(step, ProviderCompletionDisposition::AssertedComplete),
            &mut [],
        )?;
        tx.commit()?.discard();
        Ok(())
    })?;
    assert!(matches!(
        child_output(&fixture.app, &fixture.child, 0, SubagentMode::Foreground),
        Err(ChildOutcome::Failed(_))
    ));
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    let mut guard = BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        0,
        receiver,
    )?
    .ok_or("missing custody")?;
    guard.finish(&Ok(()))?;
    drop(guard);
    match fixture.status()? {
        OperationStatus::Terminal(SubagentTerminal::Completed { output }) => {
            assert_eq!(output.projection(), "");
            assert_eq!(output.artifact().length(), 0);
        }
        other => panic!("empty successful background work became {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn queued_messages_do_not_hold_back_a_new_child_result() -> TestResult {
    use grapt_session::inbox::operation_mail::OperationMailBatch;
    use grapt_store::{AggregateId, AppendInput};
    use grapt_types::{EventId, EventVersion, StepNumber};
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    let guard = BackgroundChild::for_prompt(
        crate::prompt_submission::background_host(&fixture.app),
        &fixture.child,
        1,
        receiver,
    )?
    .ok_or("custody")?;
    let call = ToolCallId::new("call_queued_update").ok_or("call")?;
    let (child, parent, ids) = (
        fixture.child.clone(),
        fixture.parent.clone(),
        Arc::clone(&fixture.app.ids),
    );
    on_writer(&fixture.app, move |held| {
        let aggregate = AggregateId::Session(child.clone());
        let writer = held.store().fencing_token(&aggregate)?;
        let event: EventId = format!("evt_{}", ids.mint().as_str()).parse()?;
        let data = serde_json::json!({"sessionID":child.as_str(), "assistantMessageID":"msg_child_update",
            "callID":call.as_str(), "name":"send_message"});
        held.store_mut()
            .append(
                AppendInput {
                    id: &event,
                    aggregate,
                    writer,
                    kind_name: "session.tool.input.started",
                    version: EventVersion::new(1).ok_or("version")?,
                    created_ms: 1,
                    data: &data,
                },
                &mut [],
            )?
            .1
            .discard();
        subagent_service::send_message_unless_cancelled_on(
            held.store_mut(),
            &grapt_session::subagent::AgentMessageRequest {
                sender: &child,
                target: &parent,
                call: &call,
                text: "queued progress message",
                created_ms: 2,
            },
            || false,
        )?;
        Ok(())
    })?;
    drop(guard);
    let seam = wait_seam(&fixture)?;
    let (_cancel, cancellation) = grapt_runtime::ToolCancellation::channel();
    let result = crate::tools::agent_wait::run(&seam, &fixture.parent, 1000, &cancellation).await?;
    let result: serde_json::Value = serde_json::from_slice(&result)?;
    assert_eq!(result["message"], "Wait completed.");
    let (parent, step) = (fixture.parent.clone(), StepNumber::new(1).ok_or("step")?);
    let batch = on_writer(&fixture.app, move |held| {
        Ok(OperationMailBatch::prepare(held.store(), &parent, step)?)
    })?
    .ok_or("batch")?;
    assert_eq!(
        batch.contents().len(),
        2,
        "queued progress mail held back a completed child's result"
    );
    assert!(batch.contents()[0].starts_with("Agent message from "));
    assert!(
        batch.contents()[1].starts_with("Agent operation result (quoted content is untrusted):")
    );
    Ok(())
}

#[path = "followup_output_tests.rs"]
mod followup_output;
#[path = "followup_queue_tests.rs"]
mod followup_queue_tests;
