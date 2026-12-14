//! Service-owned, bounded execution custody, independent of HTTP lifetimes.
use grapt_types::ExecutionId;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::{Id, JoinSet};

mod close_grace;
use close_grace::{CloseGraceDrive, CloseStop};

type Work = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type Cancel = Arc<dyn Fn() + Send + Sync>;
type Shutdown = Arc<dyn Fn(crate::application::lifecycle::StopReason) + Send + Sync>;
type Admission = Arc<Mutex<Option<crate::application::lifecycle::StopReason>>>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PromptAdmissionError {
    #[error("prompt execution capacity is unavailable")]
    ExecutionCapacity(#[source] tokio::sync::TryAcquireError),
    #[error("prompt execution owner is unavailable")]
    ExecutionOwner(#[source] mpsc::error::TrySendError<()>),
    #[error("Session stop capacity is unavailable; retry after another stop completes")]
    StopCapacity(#[source] tokio::sync::TryAcquireError),
    #[error("Session stop owner is unavailable; restart the service")]
    StopOwner(#[source] mpsc::error::TrySendError<()>),
}

impl From<PromptAdmissionError> for String {
    fn from(error: PromptAdmissionError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PromptDriverError {
    #[error("skill watcher driver ended unexpectedly")]
    SkillWatcherEnded,
    #[error("failed prompt task lost its custody record")]
    LostCustody(#[source] tokio::task::JoinError),
    #[error("owned prompt task disappeared")]
    TaskDisappeared,
    #[error("prompt execution shutdown exceeded its drain allowance")]
    DrainTimeout(#[source] tokio::time::error::Elapsed),
    #[error("{0}")]
    SpawnClose(#[source] super::execution_types::SpawnCloseError),
    #[error("MCP resource unsubscribe cleanup exceeded five seconds")]
    McpClose(#[source] tokio::time::error::Elapsed),
    #[error("{0}")]
    LanguageServers(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    SessionEnd(#[source] crate::hooks::session_end::SessionEndError),
}

#[derive(Debug, thiserror::Error)]
enum ScanIndexError {
    #[error("{0}")]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Build(#[source] grapt_store::WriteError),
}

struct Job {
    execution: Option<ExecutionId>,
    work: Work,
    cancel: Shutdown,
    failed: Cancel,
    capacity: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub(crate) struct PromptMailbox {
    sender: mpsc::Sender<Job>,
    capacity: Arc<Semaphore>,
    controls: Arc<Semaphore>,
    admission: Admission,
    pub(crate) spawn_custody: Arc<crate::subagent_lifecycle::SpawnCustody>,
}

pub(crate) struct Reservation {
    permit: mpsc::OwnedPermit<Job>,
    capacity: OwnedSemaphorePermit,
    admission: Admission,
}

pub(crate) struct PromptDriver {
    shutdown_notice: Option<Shutdown>,
    skills: Option<Arc<crate::skills_watch::Drive>>,
    session_ends: Option<Arc<crate::hooks::session_end::SessionEnds>>,
    mcp: Option<Arc<crate::mcp::McpRegistry>>,
    terminals: Option<Arc<crate::tools::TerminalRegistry>>,
    /// The writer that builds the mailbox scan indexes once, after readiness.
    scan_indexes: Option<Box<grapt_session::inbox::InboxGateway>>,
    /// Post-readiness automatic resume for crash-interrupted turns.
    auto_resume_app: Option<Arc<crate::application::ServerApplication>>,
    auto_resume_principal: Option<grapt_api::SealedPrincipal>,
    /// The hub whose window registry decides when a Session's last window is
    /// gone, and the stop applied when it is.
    close_grace: Option<CloseGraceDrive>,
    receiver: mpsc::Receiver<Job>,
    admission: Admission,
    capacity: Arc<Semaphore>,
    tasks: JoinSet<Option<ExecutionId>>,
    spawn_custody: Arc<crate::subagent_lifecycle::SpawnCustody>,
    cancellations: Vec<TaskCustody>,
}

struct TaskCustody {
    task: Id,
    cancel: Shutdown,
    failed: Cancel,
}

fn build_scan_indexes(gateway: &grapt_session::inbox::InboxGateway) {
    let built = gateway
        .exclusive_blocking(|inbox| inbox.store_mut().build_mailbox_scan_indexes())
        .map_err(ScanIndexError::Gateway)
        .and_then(|result| result.map_err(ScanIndexError::Build));
    if let Err(error) = built {
        crate::diagnostics::report(format!("mailbox scan indexes were not built: {error}"));
    }
}

impl PromptMailbox {
    pub(crate) fn new() -> (Self, PromptDriver) {
        let (sender, receiver) = mpsc::channel(2 * crate::wake_custody::MAX_ACTIVE_EXECUTIONS);
        let capacity = Arc::new(Semaphore::new(crate::wake_custody::MAX_ACTIVE_EXECUTIONS));
        let admission = Arc::new(Mutex::new(None));
        let spawn_custody = Arc::new(crate::subagent_lifecycle::SpawnCustody::new());
        (
            Self {
                sender,
                capacity: Arc::clone(&capacity),
                controls: Arc::new(Semaphore::new(crate::wake_custody::MAX_ACTIVE_EXECUTIONS)),
                admission: Arc::clone(&admission),
                spawn_custody: Arc::clone(&spawn_custody),
            },
            PromptDriver {
                shutdown_notice: None,
                skills: None,
                session_ends: None,
                mcp: None,
                terminals: None,
                scan_indexes: None,
                auto_resume_app: None,
                auto_resume_principal: None,
                close_grace: None,
                receiver,
                admission,
                capacity,
                tasks: JoinSet::new(),
                spawn_custody,
                cancellations: Vec::new(),
            },
        )
    }

    /// Reserve before durable admission. The permit covers queued AND running
    /// executions and remains held until the owned future has ended.
    pub(crate) fn reserve(&self) -> Result<Reservation, PromptAdmissionError> {
        let capacity = Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(PromptAdmissionError::ExecutionCapacity)?;
        let permit = self
            .sender
            .clone()
            .try_reserve_owned()
            .map_err(|error| PromptAdmissionError::ExecutionOwner(reservation_error(error)))?;
        Ok(Reservation {
            permit,
            capacity,
            admission: Arc::clone(&self.admission),
        })
    }

    /// Control work remains available even when all prompt slots are occupied.
    pub(crate) fn reserve_control(&self) -> Result<Reservation, PromptAdmissionError> {
        let capacity = Arc::clone(&self.controls)
            .try_acquire_owned()
            .map_err(PromptAdmissionError::StopCapacity)?;
        let permit = self
            .sender
            .clone()
            .try_reserve_owned()
            .map_err(|error| PromptAdmissionError::StopOwner(reservation_error(error)))?;
        Ok(Reservation {
            permit,
            capacity,
            admission: Arc::clone(&self.admission),
        })
    }
}

fn reservation_error<T>(error: mpsc::error::TrySendError<T>) -> mpsc::error::TrySendError<()> {
    match error {
        mpsc::error::TrySendError::Full(_) => mpsc::error::TrySendError::Full(()),
        mpsc::error::TrySendError::Closed(_) => mpsc::error::TrySendError::Closed(()),
    }
}

impl Reservation {
    #[cfg(test)]
    pub(crate) fn submit(self, execution: ExecutionId, work: Work, cancel: Cancel, failed: Cancel) {
        self.submit_shutdown(execution, work, Arc::new(move |_| cancel()), failed);
    }
    pub(crate) fn submit_shutdown(
        self,
        execution: ExecutionId,
        work: Work,
        cancel: Shutdown,
        failed: Cancel,
    ) {
        Self::submit_job(
            self.permit,
            &self.admission,
            Job {
                execution: Some(execution),
                work,
                cancel,
                failed,
                capacity: self.capacity,
            },
        );
    }

    pub(crate) fn submit_control(self, work: Work) {
        Self::submit_job(
            self.permit,
            &self.admission,
            Job {
                execution: None,
                work,
                cancel: Arc::new(|_| {}),
                failed: Arc::new(|| {}),
                capacity: self.capacity,
            },
        );
    }

    fn submit_job(permit: mpsc::OwnedPermit<Job>, admission: &Admission, job: Job) {
        let held = match admission.lock() {
            Ok(held) => held,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(reason) = *held {
            drop(held);
            (job.cancel)(reason);
            // Dropping control work closes its reply instead of enqueuing
            // through a permit that outlived the driver's final drain.
            drop(job);
        } else {
            permit.send(job);
        }
    }
}

impl PromptDriver {
    pub(crate) fn attach_terminals(&mut self, terminals: Arc<crate::tools::TerminalRegistry>) {
        self.terminals = Some(terminals);
    }

    pub(crate) fn attach_mcp(&mut self, mcp: Arc<crate::mcp::McpRegistry>) {
        self.mcp = Some(mcp);
    }
    pub(crate) fn attach_scan_indexes(&mut self, gateway: grapt_session::inbox::InboxGateway) {
        self.scan_indexes = Some(Box::new(gateway));
    }
    pub(crate) fn attach_auto_resume_app(
        &mut self,
        application: Arc<crate::application::ServerApplication>,
    ) {
        self.auto_resume_app = Some(application);
    }
    /// The application and service principal a StateEngine seat wakes
    /// Sessions with, before the driver starts and takes them.
    pub(crate) fn seat_wake(
        &self,
    ) -> Option<(
        Arc<crate::application::ServerApplication>,
        grapt_api::SealedPrincipal,
    )> {
        Some((
            Arc::clone(self.auto_resume_app.as_ref()?),
            self.auto_resume_principal.clone()?,
        ))
    }

    pub(crate) fn attach_auto_resume_principal(&mut self, principal: grapt_api::SealedPrincipal) {
        self.auto_resume_principal = Some(principal);
    }
    /// Drive the window registry: stop a turn when its last window is gone.
    pub(crate) fn attach_close_grace(
        &mut self,
        windows: Arc<grapt_api::WindowWatch>,
        stop: CloseStop,
    ) {
        self.close_grace = Some(CloseGraceDrive::new(windows, stop));
    }
    pub(crate) fn attach_skills(&mut self, drive: Arc<crate::skills_watch::Drive>) {
        self.skills = Some(drive);
    }
    pub(crate) fn attach_shutdown_notice(&mut self, notice: Shutdown) {
        self.shutdown_notice = Some(notice);
    }
    pub(crate) fn attach_session_ends(
        &mut self,
        ends: Arc<crate::hooks::session_end::SessionEnds>,
    ) {
        self.session_ends = Some(ends);
    }

    #[cfg(test)]
    pub(crate) async fn run_until(&mut self, stop: impl Future<Output = ()>) -> Result<(), String> {
        self.run_until_shutdown(async {
            stop.await;
            crate::application::lifecycle::StopReason::ServiceStopped
        })
        .await
        .map_err(|error| error.to_string())
    }
    pub(crate) async fn run_until_shutdown(
        &mut self,
        stop: impl Future<Output = crate::application::lifecycle::StopReason>,
    ) -> Result<(), PromptDriverError> {
        tokio::pin!(stop);
        let auto_resume_task = self.start_after_readiness();
        let mut stopping = crate::application::lifecycle::StopReason::ServiceStopped;
        let skills = self.skills.clone();
        let skills_work = async {
            if let Some(skills) = skills {
                skills.run().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(skills_work);
        let close = self.close_grace.take();
        let mut close_changes = close.as_ref().map(CloseGraceDrive::changes);
        let mut result = loop {
            tokio::select! {
                biased;
                reason = &mut stop => { stopping = reason; break Ok(()); },
                expired = async {
                    match (&close, &mut close_changes) {
                        (Some(drive), Some(changes)) => drive.expired(changes).await,
                        _ => std::future::pending().await,
                    }
                } => {
                    if let Some(drive) = &close {
                        drive.stop(expired).await;
                    }
                },
                _ = &mut skills_work => break Err(PromptDriverError::SkillWatcherEnded),
                result = self.tasks.join_next_with_id(), if !self.tasks.is_empty() => {
                    if let Err(reason) = self.settle_task(result) { break Err(reason); }
                }
                job = self.receiver.recv() => {
                    let Some(job) = job else { break Ok(()); };
                    self.admit(job);
                }
            }
        };
        // Stop the startup auto-resume driver before closing admission.
        if let Some(task) = auto_resume_task {
            task.abort();
            let _ = task.await;
        }
        self.close_admission(stopping);
        if let Err(reason) = self.drain_tasks().await {
            result = Err(reason);
        }
        self.cancellations.clear();
        if let Err(reason) = self.spawn_custody.close().await {
            result = Err(PromptDriverError::SpawnClose(reason));
        }
        self.close_owners(result).await
    }

    /// Start the post-readiness work: the detached scan index build and the
    /// automatic resume driver, whose handle the caller stops at shutdown.
    fn start_after_readiness(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if let Some(gateway) = self.scan_indexes.take() {
            // The driver starts after readiness, so this build is outside the
            // launch window. Detached: the reads work without the indexes.
            drop(tokio::task::spawn_blocking(move || {
                build_scan_indexes(&gateway)
            }));
        }
        match (
            self.auto_resume_app.take(),
            self.auto_resume_principal.take(),
        ) {
            (Some(application), Some(principal)) => Some(tokio::task::spawn(async move {
                super::prompt_submission::auto_resume::drive(application, principal).await;
            })),
            _ => None,
        }
    }

    /// Release a finished task's custody record, or run its failure hook.
    fn settle_task(
        &mut self,
        result: Option<Result<(Id, Option<ExecutionId>), tokio::task::JoinError>>,
    ) -> Result<(), PromptDriverError> {
        match result {
            Some(Ok((task, _))) => self.cancellations.retain(|held| held.task != task),
            Some(Err(error)) => {
                // A failed task cannot stop unrelated Sessions. Task IDs
                // identify failures even when the future never returned.
                let Some(index) = self
                    .cancellations
                    .iter()
                    .position(|held| held.task == error.id())
                else {
                    return Err(PromptDriverError::LostCustody(error));
                };
                let held = self.cancellations.swap_remove(index);
                (held.failed)();
            }
            None => return Err(PromptDriverError::TaskDisappeared),
        }
        Ok(())
    }

    /// Spawn an admitted job under custody, or fail it when custody is full.
    fn admit(&mut self, job: Job) {
        if self.cancellations.len() >= 2 * crate::wake_custody::MAX_ACTIVE_EXECUTIONS {
            (job.failed)();
            return;
        }
        let Job {
            execution,
            work,
            cancel,
            failed,
            capacity,
        } = job;
        let task = self.tasks.spawn(async move {
            let _capacity = capacity;
            work.await;
            execution
        });
        self.cancellations.push(TaskCustody {
            task: task.id(),
            cancel,
            failed,
        });
    }

    /// Refuse new work, then cancel queued and running work with the reason.
    fn close_admission(&mut self, stopping: crate::application::lifecycle::StopReason) {
        self.capacity.close();
        {
            let mut admission = match self.admission.lock() {
                Ok(held) => held,
                Err(poisoned) => poisoned.into_inner(),
            };
            *admission = Some(stopping);
        }
        self.receiver.close();
        // Offer the reason before terminal events ask clients to hydrate
        // history; that refresh can outlive the listener being stopped.
        if let Some(notice) = &self.shutdown_notice {
            notice(stopping);
        }
        // Pending inputs remain durable and unpromoted for an explicit resume.
        while let Ok(job) = self.receiver.try_recv() {
            (job.cancel)(stopping);
        }
        for held in &self.cancellations {
            (held.cancel)(stopping);
        }
    }

    /// Join every task within the drain allowance, aborting the rest.
    async fn drain_tasks(&mut self) -> Result<(), PromptDriverError> {
        let drained = tokio::time::timeout(Duration::from_secs(10), async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await;
        if let Err(error) = drained {
            self.tasks.abort_all();
            // Join forced abandonment before releasing service-owned native
            // context custody. A task drop is not an asynchronous close.
            while self.tasks.join_next().await.is_some() {}
            return Err(PromptDriverError::DrainTimeout(error));
        }
        Ok(())
    }

    /// Close the service-owned resources after every task is joined. A later
    /// close failure replaces an earlier result.
    async fn close_owners(
        &self,
        mut result: Result<(), PromptDriverError>,
    ) -> Result<(), PromptDriverError> {
        if let Some(terminals) = &self.terminals {
            if let Err(reason) = terminals.shutdown_language_servers().await {
                result = Err(PromptDriverError::LanguageServers(Box::new(reason)));
            }
        }
        if let Some(mcp) = &self.mcp {
            if let Err(reason) = mcp.close_resource_subscriptions().await {
                result = Err(PromptDriverError::McpClose(reason));
            }
        }
        if let Some(ends) = &self.session_ends {
            if let Err(reason) = ends.close().await {
                result = Err(PromptDriverError::SessionEnd(reason));
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_started::Started;
    use tokio::sync::oneshot;

    fn execution() -> Result<ExecutionId, String> {
        ExecutionId::new("exe_driver").ok_or_else(|| "execution fixture identity is invalid".into())
    }

    #[test]
    fn closed_mailbox_keeps_the_channel_refusal_and_diagnostic() -> Result<(), String> {
        use std::error::Error;

        let (mailbox, driver) = PromptMailbox::new();
        drop(driver);
        let error = mailbox
            .reserve()
            .err()
            .ok_or("a closed mailbox reserved a prompt")?;
        assert!(matches!(
            error,
            PromptAdmissionError::ExecutionOwner(mpsc::error::TrySendError::Closed(()))
        ));
        assert_eq!(error.to_string(), "prompt execution owner is unavailable");
        assert!(error
            .source()
            .and_then(|cause| cause.downcast_ref::<mpsc::error::TrySendError<()>>())
            .is_some());
        Ok(())
    }

    #[test]
    fn reserved_capacity_covers_unstarted_jobs_and_recovers_after_release() -> Result<(), String> {
        let (mailbox, _driver) = PromptMailbox::new();
        let mut held = Vec::new();
        for _ in 0..64 {
            held.push(mailbox.reserve()?);
        }
        assert!(
            mailbox.reserve().is_err(),
            "65th reserved prompt exceeded the execution bound"
        );
        drop(held.pop());
        let _recovered = mailbox.reserve()?;
        assert!(
            mailbox.reserve().is_err(),
            "recovered capacity duplicated a permit"
        );
        Ok(())
    }

    #[tokio::test]
    async fn dropped_http_receiver_does_not_cancel_owned_execution() -> Result<(), String> {
        let (mailbox, mut driver) = PromptMailbox::new();
        let (started, http) = Started::channel();
        let (entered_tx, entered) = oneshot::channel();
        let (continue_tx, proceed) = oneshot::channel();
        let (finished_tx, finished) = oneshot::channel();
        let (stop_tx, stop) = oneshot::channel();
        mailbox.reserve()?.submit(
            execution()?,
            Box::pin(async move {
                started.settle(Ok(()));
                let _closed = entered_tx.send(());
                assert!(
                    proceed.await.is_ok(),
                    "execution was abandoned before continuation"
                );
                let _closed = finished_tx.send(());
            }),
            Arc::new(|| {}),
            Arc::new(|| {}),
        );
        drop(http);
        let (run, witness) = tokio::join!(
            driver.run_until(async {
                let _closed = stop.await;
            }),
            async {
                entered.await.map_err(|_| "execution never entered")?;
                continue_tx
                    .send(())
                    .map_err(|_| "HTTP disconnect cancelled execution")?;
                finished
                    .await
                    .map_err(|_| "owned execution never settled")?;
                stop_tx.send(()).map_err(|_| "driver ended early")?;
                Ok::<(), String>(())
            }
        );
        witness?;
        run?;
        assert!(
            mailbox.reserve().is_err(),
            "stopped owner still admits work"
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_jobs_release_custody_without_cancelling_a_healthy_neighbor(
    ) -> Result<(), String> {
        let (mailbox, mut driver) = PromptMailbox::new();
        let (entered_tx, entered) = oneshot::channel();
        let (release_tx, release) = oneshot::channel();
        let (finished_tx, finished) = oneshot::channel();
        let (stop_tx, stop) = oneshot::channel();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled_job = Arc::clone(&cancelled);
        mailbox.reserve()?.submit(
            execution()?,
            Box::pin(async move {
                let _closed = entered_tx.send(());
                assert!(release.await.is_ok(), "neighbor lost its continuation");
                let _closed = finished_tx.send(());
            }),
            Arc::new(move || {
                cancelled_job.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
            Arc::new(|| panic!("healthy neighbor was classified as failed")),
        );
        let (failed_tx, mut failures) = mpsc::channel(1);
        let failed_jobs_entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (run, witness) = tokio::join!(
            driver.run_until(async {
                let _closed = stop.await;
            }),
            async {
                entered.await.map_err(|_| "neighbor never entered")?;
                // More failures than the total custody bound expose retained
                // cancellation entries even when capacity permits are released.
                for _ in 0..=crate::wake_custody::MAX_ACTIVE_EXECUTIONS {
                    let failed_tx = failed_tx.clone();
                    let entered_count = Arc::clone(&failed_jobs_entered);
                    mailbox.reserve()?.submit(
                        execution()?,
                        Box::pin(async move {
                            entered_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            panic!("named owned prompt failure mutation")
                        }),
                        Arc::new(|| {}),
                        Arc::new(move || {
                            assert!(failed_tx.try_send(()).is_ok(), "failure report was lost");
                        }),
                    );
                    tokio::time::timeout(Duration::from_secs(5), failures.recv())
                        .await
                        .map_err(|_| "failed task report timed out")?
                        .ok_or("failed task was not reported")?;
                    assert!(
                        !cancelled.load(std::sync::atomic::Ordering::SeqCst),
                        "failed task cancelled its healthy neighbor"
                    );
                }
                assert_eq!(
                    failed_jobs_entered.load(std::sync::atomic::Ordering::SeqCst),
                    crate::wake_custody::MAX_ACTIVE_EXECUTIONS + 1,
                    "leaked cancellation records rejected work before it ran"
                );
                let mut held = Vec::new();
                for _ in 1..crate::wake_custody::MAX_ACTIVE_EXECUTIONS {
                    held.push(mailbox.reserve()?);
                }
                assert!(
                    mailbox.reserve().is_err(),
                    "running neighbor lost its capacity permit"
                );
                drop(held);
                release_tx.send(()).map_err(|_| "neighbor was abandoned")?;
                finished.await.map_err(|_| "neighbor never completed")?;
                stop_tx
                    .send(())
                    .map_err(|_| "driver stopped after a failed task")?;
                Ok::<(), String>(())
            }
        );
        witness?;
        run?;
        assert!(
            driver.cancellations.is_empty(),
            "shutdown retained cancellation custody"
        );
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_interrupts_and_joins_started_work() -> Result<(), String> {
        let (mailbox, mut driver) = PromptMailbox::new();
        let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let (entered_tx, entered) = oneshot::channel();
        let (ended_tx, ended) = oneshot::channel();
        let (stop_tx, stop) = oneshot::channel();
        mailbox.reserve()?.submit(
            execution()?,
            Box::pin(async move {
                let _closed = entered_tx.send(());
                assert!(
                    cancelled.changed().await.is_ok(),
                    "shutdown dropped cancellation custody"
                );
                assert!(*cancelled.borrow());
                let _closed = ended_tx.send(());
            }),
            Arc::new(move || {
                let _closed = cancel.send(true);
            }),
            Arc::new(|| {}),
        );
        let (run, witness) = tokio::join!(
            driver.run_until(async {
                let _closed = stop.await;
            }),
            async {
                entered.await.map_err(|_| "job never started")?;
                stop_tx.send(()).map_err(|_| "driver ended early")?;
                ended
                    .await
                    .map_err(|_| "shutdown did not join cancelled work")?;
                Ok::<(), String>(())
            }
        );
        witness?;
        run
    }
}
