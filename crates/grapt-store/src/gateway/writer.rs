//! The writer thread: owns the store and runs queued jobs one at a time,
//! each write in a transaction of its own.
use super::checkpoint::{self, Worker};
use super::job::Job;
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
    ) -> Result<Self, GatewayError> {
        let start = |error: &dyn std::fmt::Display| GatewayError::Start(error.to_string());
        // Restored on close: the store leaves as it arrived.
        let autocheckpoint: i64 = store
            .connection()
            .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))
            .map_err(|error| start(&error))?;
        let connection = store.connection();
        let worker = connection
            .pragma_update(None, "wal_autocheckpoint", 0)
            .map_err(|error| start(&error))
            .and_then(|()| Worker::start(connection, readers, checkpoints));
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
}

impl Serving {
    fn serve(self, mut store: EventStore) -> Result<EventStore, GatewayError> {
        let Self {
            mut queue,
            admission,
            worker,
            autocheckpoint,
        } = self;
        let served = drain(&mut queue, &admission, &worker, &mut store);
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

/// Run queued jobs until the queue ends or a job leaves the writer unable
/// to continue.
fn drain(
    queue: &mut mpsc::Receiver<Job>,
    admission: &Admission,
    worker: &Worker,
    store: &mut EventStore,
) -> Result<(), GatewayError> {
    while let Some(job) = queue.blocking_recv() {
        if let Job::Run(run) = job {
            let healthy = run.run(store);
            worker.nudge();
            healthy.map_err(GatewayError::WriterStopped)?;
        }
        // Seen after every job, so a close that could not queue its wake-up
        // still ends the writer once the queue drains.
        if admission.closing() {
            queue.close();
        }
    }
    Ok(())
}
