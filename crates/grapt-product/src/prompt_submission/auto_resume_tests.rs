//! Recovery writes run on the driver's own task: aborting and joining the
//! driver cannot leave one to commit afterwards.
use super::*;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_driver_cannot_join_before_its_recovery_write_lands() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("resume.sqlite3"), "resume")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "aborted resume fixture",
    )?)?;
    // Another owner holds the inbox, so the recovery write waits for it.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (locked, holding) = std::sync::mpsc::channel::<()>();
    let gateway = app.inbox_gateway();
    let holder = std::thread::spawn(move || {
        gateway.exclusive_blocking(move |_held| {
            let _ = locked.send(());
            let _ = released.recv();
        })
    });
    holding.recv()?;
    let (started, running) = tokio::sync::oneshot::channel();
    let (writer, target) = (Arc::clone(&app), session.clone());
    let mut task = tokio::spawn(async move {
        let _ = started.send(());
        on_writer(&writer, move |inbox| {
            inbox.hold_native_mail_wakes(&target, 1)
        })
    });
    running.await?;
    task.abort();
    let early = tokio::time::timeout(Duration::from_millis(200), &mut task).await;
    release.send(())?;
    holder.join().map_err(|_| "inbox holder panicked")??;
    let written = task.await;
    assert!(early.is_err(), "the aborted driver joined before its write");
    written?.map_err(|error| format!("the recovery write failed: {error}"))?;
    let hold = app
        .inbox_gateway()
        .exclusive_blocking(move |inbox| inbox.native_mail_hold(&session))??;
    assert!(hold.is_some(), "the recovery write was not durable at join");
    Ok(())
}

#[derive(Debug)]
struct PanicAfterCommit(std::sync::atomic::AtomicBool);

impl grapt_store::commit_executor::CommitExecutor for PanicAfterCommit {
    fn execute(&self, work: &mut dyn FnMut()) {
        work();
        if self.0.swap(false, std::sync::atomic::Ordering::SeqCst) {
            panic!("injected panic after COMMIT");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admission_whose_answer_is_lost_stays_unconfirmed() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("lost.sqlite3"), "lost")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "lost admission fixture",
    )?)?;
    let principal = crate::undo_route::route_capacity_tests::host_principal(root.path(), &app)?;
    app.ensure_session_writer(&session)?;
    app.inbox_gateway().exclusive_blocking(|inbox| {
        inbox
            .store_mut()
            .install_commit_executor(Arc::new(PanicAfterCommit(true.into())));
    })?;
    let input: MessageId = "msg_lost_resume".parse()?;
    let admitted = submit_auto_resume(
        &app,
        principal,
        AutoResumeInput {
            session: session.clone(),
            input: input.clone(),
            turn_origin_seq: 0,
            text: "resume".into(),
            description: None,
            metadata: None,
        },
    )
    .await;
    match admitted {
        Ok(AutoResumeAdmission::Unconfirmed(_)) => {}
        Ok(_) => return Err("a lost admission answer was reported as settled".into()),
        Err(error) => return Err(format!("a lost admission answer was refused: {error}").into()),
    }
    // It did commit: the next claim finds it rather than retiring it blind.
    app.inbox_gateway()
        .exclusive_blocking(move |inbox| inbox.admission_coordinates_in(&session, &input))??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_writer_preserves_sqlite_resume_scan_and_claim_errors() -> TestResult {
    use std::error::Error;

    let root = tempfile::tempdir()?;
    let store = EventStore::open(&root.path().join("malformed-resume.sqlite3"), "resume")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    app.inbox_gateway().exclusive_blocking(|inbox| {
        let tx = inbox.store_mut().governed_transaction()?;
        tx.execute(
            "ALTER TABLE pending_resume RENAME COLUMN turn_origin_seq TO damaged_origin",
            [],
        )?;
        tx.commit()?.discard();
        Ok::<_, grapt_store::WriteError>(())
    })??;
    let claimant = Arc::clone(&app);
    let row = PendingRow {
        session: "ses_resume_claim_error".parse()?,
        turn_origin_seq: 1,
        interrupted_execution_id: "exe_resume_claim_error".to_owned(),
        attempts: 0,
    };
    let scan = on_writer(&app, |inbox| {
        recovery::list_runnable_after(inbox.store().connection(), "", AUTO_RESUME_PAGE_SIZE)
    })
    .err()
    .ok_or("scan accepted malformed pending_resume schema")?;
    let claim = on_writer(&app, move |inbox| {
        claim_row(&claimant, inbox.store_mut(), &row)
    })
    .err()
    .ok_or("claim accepted malformed pending_resume schema")?;
    assert!(matches!(
        scan,
        ResumeWriterError::Recovery(ResumeError::ResumeListPrepare(_))
    ));
    assert!(matches!(
        claim,
        ResumeWriterError::Recovery(ResumeError::ResumeReadPrepare(_))
    ));
    for refusal in [&scan, &claim] {
        let sqlite = refusal
            .source()
            .and_then(Error::source)
            .and_then(|cause| cause.downcast_ref::<rusqlite::Error>())
            .ok_or("SQLite cause was lost")?;
        assert!(sqlite
            .to_string()
            .contains("no such column: turn_origin_seq"));
    }
    Ok(())
}
