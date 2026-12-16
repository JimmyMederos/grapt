//! The writer thread: owns the store and runs queued jobs one at a time,
//! each write in a transaction of its own, each admitted by the WAL cap.
use super::checkpoint::{self, Worker};
use super::job::Job;
use super::wal_cap::{Refusal, WalCap};
use super::{Admission, GatewayError};
use crate::read_pool::ReadPool;
use crate::EventStore;
use std::sync::Arc;
use std::thread::{JoinHandle, ThreadId};
use tokio::sync::mpsc;

/// The running writer thread. It ends once the gateway is closing, or every
/// handle has dropped, and the queue is drained; it hands the store back.
#[derive(Debug)]
pub(super) struct Thread(JoinHandle<Result<EventStore, GatewayError>>);

impl Thread {
    pub(super) fn spawn(
        store: EventStore,
        queue: mpsc::Receiver<Job>,
        admission: Arc<Admission>,
        readers: Option<&ReadPool>,
        checkpoints: Arc<checkpoint::State>,
        wal_cap_bytes: u64,
    ) -> Result<Self, GatewayError> {
        let start = |error: &dyn std::fmt::Display| GatewayError::Start(error.to_string());
        let cap = WalCap::new(readers, wal_cap_bytes);
        // Restored on close: the store leaves as it arrived.
        let autocheckpoint: i64 = store
            .connection()
            .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))
            .map_err(|error| start(&error))?;
        let connection = store.connection();
        let worker = connection
            .pragma_update(None, "wal_autocheckpoint", 0)
            .map_err(|error| start(&error))
            .and_then(|()| Worker::start(connection, readers, Arc::clone(&checkpoints)));
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                let _ = connection.pragma_update(None, "wal_autocheckpoint", autocheckpoint);
                return Err(error);
            }
        };
        let serving = Serving {
            queue,
            admission,
            worker,
            autocheckpoint,
            cap,
            checkpoints,
        };
        std::thread::Builder::new()
            .name("grapt-store-writer".into())
            .spawn(move || serving.serve(store))
            .map(Self)
            .map_err(|error| start(&error))
    }

    pub(super) fn join(self) -> Result<EventStore, GatewayError> {
        self.0.join().map_err(|_| GatewayError::Panicked)?
    }

    pub(super) fn id(&self) -> ThreadId {
        self.0.thread().id()
    }
}

struct Serving {
    queue: mpsc::Receiver<Job>,
    admission: Arc<Admission>,
    worker: Worker,
    autocheckpoint: i64,
    cap: WalCap,
    checkpoints: Arc<checkpoint::State>,
}

impl Serving {
    fn serve(self, mut store: EventStore) -> Result<EventStore, GatewayError> {
        let Self {
            mut queue,
            admission,
            worker,
            autocheckpoint,
            cap,
            checkpoints,
        } = self;
        // However the writer ends (drained, stopped, or unwinding from a
        // panic outside any job's guard) the gateway stops admitting: no
        // read or job is accepted for a writer that is gone.
        let _closed = CloseOnExit(&admission);
        let gate = Gate {
            worker: &worker,
            cap: &cap,
            checkpoints: &checkpoints,
        };
        // A store may arrive inside a transaction its earlier owner leaked;
        // no job, and no WAL cut, runs inside it.
        let served = super::job::enter(&store)
            .and_then(|_| drain(&mut queue, &admission, &gate, &mut store));
        // Admission closes before the queue answers its waiters, so no
        // caller who has seen `Closed` can still get a read or job admitted.
        admission.close();
        // Dropping the queue answers everything still waiting with `Closed`.
        drop(queue);
        drop(worker);
        served?;
        store
            .connection()
            .pragma_update(None, "wal_autocheckpoint", autocheckpoint)
            .map_err(|error| GatewayError::Close(error.to_string()))?;
        Ok(store)
    }
}

/// Closes admission when the writer thread leaves `serve` by any path.
struct CloseOnExit<'a>(&'a Admission);

impl Drop for CloseOnExit<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// What a job passes before and after it runs.
struct Gate<'a> {
    worker: &'a Worker,
    cap: &'a WalCap,
    checkpoints: &'a checkpoint::State,
}

/// Run queued jobs until the queue ends or a job leaves the writer unable
/// to continue.
fn drain(
    queue: &mut mpsc::Receiver<Job>,
    admission: &Admission,
    gate: &Gate<'_>,
    store: &mut EventStore,
) -> Result<(), GatewayError> {
    while let Some(job) = queue.blocking_recv() {
        match job {
            Job::Run(run) => match gate.cap.admit(store.connection(), gate.checkpoints) {
                Ok(()) => {
                    let healthy = run.run(store);
                    gate.worker.nudge();
                    healthy.map_err(|error| {
                        GatewayError::WriterStopped(super::WriterStop::Cleanup {
                            context: super::RollbackContext::Drain,
                            error,
                        })
                    })?;
                }
                Err(Refusal::Refused(error)) => run.refuse(error),
                Err(Refusal::Stop(error)) => {
                    run.refuse(GatewayError::WriterStopped(error.clone()));
                    return Err(GatewayError::WriterStopped(error));
                }
            },
            Job::Exclusive(run) => {
                // Exclusive jobs (maintenance, checkpoint, cleanup) are exempt
                // from the WAL cap so they can still run to drain or inspect
                // the store when ordinary writes are refused with StorageStalled.
                let healthy = run.run(store);
                gate.worker.nudge();
                healthy.map_err(|error| {
                    GatewayError::WriterStopped(super::WriterStop::Cleanup {
                        context: super::RollbackContext::Drain,
                        error,
                    })
                })?;
            }
            Job::Close => {}
        }
        // Seen after every job, so a close that could not queue its wake-up
        // still ends the writer once the queue drains.
        if admission.closing() {
            queue.close();
        }
    }
    Ok(())
}
