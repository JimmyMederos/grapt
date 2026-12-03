//! The work the writer thread runs. A write runs in a transaction of its
//! own and is answered from that transaction's outcome; an exclusive job
//! takes the whole store. Either way the next job starts outside any
//! transaction, or the writer stops. [`write_on`] and [`exclusive_on`] run
//! the same work, with the same answers, on a store the caller holds.
use super::{Committed, Durability, GatewayError, WriteFailure};
use crate::{EventStore, GovernedTransaction};
use std::panic::{catch_unwind, AssertUnwindSafe};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use tokio::sync::oneshot;

pub(super) enum Job {
    Run(Box<dyn Run>),
    /// Wakes an idle writer so it sees the closing flag.
    Close,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Run(_) => f.write_str("Run"),
            Self::Close => f.write_str("Close"),
        }
    }
}

/// One job on the writer thread.
pub(super) trait Run: Send {
    /// `Err` means the job left the connection in a state the writer cannot
    /// safely continue from; the job has already been answered.
    fn run(self: Box<Self>, store: &mut EventStore) -> Result<(), String>;

    /// Answer `error` without running: nothing began, so nothing committed.
    fn refuse(self: Box<Self>, error: GatewayError);
}

/// Return the connection to autocommit so the next job starts clean. True
/// when a transaction was still open and has been rolled back.
pub(super) fn leave_transaction(store: &EventStore) -> Result<bool, String> {
    if store.connection().is_autocommit() {
        return Ok(false);
    }
    #[cfg(test)]
    if super::tests::ROLLBACK_FAILS.load(Ordering::SeqCst) {
        return Err("injected rollback failure".into());
    }
    store
        .connection()
        .execute_batch("ROLLBACK")
        .map(|()| true)
        .map_err(|error| error.to_string())
}

type WriteAnswer<R, E> = Result<Committed<R>, WriteFailure<E>>;
type WriteReply<R, E> = oneshot::Sender<WriteAnswer<R, E>>;

pub(super) struct Write<F, R, E> {
    durability: Durability,
    work: F,
    reply: WriteReply<R, E>,
}

impl<F, R, E> Write<F, R, E> {
    pub(super) fn new(durability: Durability, work: F, reply: WriteReply<R, E>) -> Self {
        Self {
            durability,
            work,
            reply,
        }
    }
}

impl<F, R, E> Run for Write<F, R, E>
where
    F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
    R: Send + 'static,
    E: Send + 'static,
{
    fn run(self: Box<Self>, store: &mut EventStore) -> Result<(), String> {
        let Self {
            durability,
            work,
            reply,
        } = *self;
        // A caller that stopped waiting before its write began is skipped.
        if reply.is_closed() {
            return Ok(());
        }
        let answer = transact(store, durability, work, || reply.is_closed());
        let (answer, stopped) = settle_write(store, answer);
        if let Some(answer) = answer {
            let _ = reply.send(answer);
        }
        stopped
    }

    fn refuse(self: Box<Self>, error: GatewayError) {
        let _ = self.reply.send(Err(WriteFailure::Gateway(error)));
    }
}

/// Return the connection to autocommit after a write. If that fails the
/// connection cannot be trusted, which outranks the write's own answer.
fn settle_write<R, E>(
    store: &EventStore,
    answer: Option<WriteAnswer<R, E>>,
) -> (Option<WriteAnswer<R, E>>, Result<(), String>) {
    let stopped = leave_transaction(store).map(drop);
    let answer = match (&stopped, answer) {
        (Err(error), _) => Some(Err(WriteFailure::Gateway(GatewayError::WriterStopped(
            format!("the write's transaction could not be rolled back: {error}"),
        )))),
        (Ok(()), answer) => answer,
    };
    (answer, stopped)
}

/// Before work on a store the writer thread does not own: a transaction
/// still open here was leaked by earlier work, so roll it back first, and
/// refuse if that is impossible rather than run inside it.
fn enter(store: &EventStore) -> Result<(), GatewayError> {
    leave_transaction(store).map(drop).map_err(|error| {
        GatewayError::WriterStopped(format!(
            "a transaction left open on the store could not be rolled back: {error}"
        ))
    })
}

/// Run one write on `store` in the calling thread, with the writer
/// thread's savepoint witness, panic handling and cleanup, so it answers
/// exactly as [`super::GatewayHandle::write`] would. For a store the writer
/// thread does not own yet; the caller must hold it exclusively.
pub fn write_on<F, R, E>(
    store: &mut EventStore,
    durability: Durability,
    work: F,
) -> WriteAnswer<R, E>
where
    F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E>,
{
    enter(store).map_err(WriteFailure::Gateway)?;
    let answer = transact(store, durability, work, || false);
    // Nobody can abandon this write, so `transact` always answers; the
    // fallback is the conservative answer if that ever changes.
    settle_write(store, answer)
        .0
        .unwrap_or(Err(WriteFailure::Gateway(GatewayError::OutcomeUnknown)))
}

/// Run one exclusive job on `store` in the calling thread, with the writer
/// thread's panic handling and cleanup, so it answers exactly as
/// [`super::GatewayHandle::exclusive`] would. For a store the writer thread
/// does not own yet; the caller must hold it exclusively.
pub fn exclusive_on<R>(
    store: &mut EventStore,
    work: impl FnOnce(&mut EventStore) -> R,
) -> Result<R, GatewayError> {
    enter(store)?;
    run_exclusive(store, work).0
}

/// Run a projection on a connection the caller already holds exclusively.
/// The connection refuses writes, including with previously prepared SQL.
pub fn project_read_only<R>(
    store: &EventStore,
    project: impl FnOnce() -> R,
) -> Result<R, GatewayError> {
    enter(store)?;
    let ran = match store.with_read_only(|| catch_unwind(AssertUnwindSafe(project))) {
        Ok(ran) => ran,
        Err(error) => {
            enter(store)?;
            return Err(GatewayError::Read(format!(
                "could not set or restore query_only: {error}"
            )));
        }
    };
    settle_exclusive(store, ran).0
}

/// Run `work`, then return the connection to autocommit. The second value
/// is `Err` when the connection could not be cleaned.
fn run_exclusive<R>(
    store: &mut EventStore,
    work: impl FnOnce(&mut EventStore) -> R,
) -> (Result<R, GatewayError>, Result<(), String>) {
    let ran = catch_unwind(AssertUnwindSafe(|| work(store)));
    settle_exclusive(store, ran)
}

fn settle_exclusive<R>(
    store: &EventStore,
    ran: std::thread::Result<R>,
) -> (Result<R, GatewayError>, Result<(), String>) {
    let left = leave_transaction(store);
    let answer = match (ran, &left) {
        (_, Err(error)) => Err(GatewayError::WriterStopped(format!(
            "the job left a transaction open that could not be rolled back: {error}"
        ))),
        (Err(_), Ok(_)) => Err(GatewayError::ExclusivePanicked),
        (Ok(_), Ok(true)) => Err(GatewayError::LeftOpen),
        (Ok(value), Ok(false)) => Ok(value),
    };
    (answer, left.map(drop))
}

/// A fresh savepoint name for one write's work. Its absence when the work
/// returns is the witness that the work ended its transaction, whether it
/// began another or not; the name is drawn per write so work cannot recreate
/// it in a transaction of its own.
fn witness() -> Result<String, GatewayError> {
    savepoint_name().map_err(|error| GatewayError::Storage(format!("savepoint name: {error}")))
}

/// A savepoint name no work can predict, for a transaction-ended witness.
pub(crate) fn savepoint_name() -> Result<String, getrandom::Error> {
    let drawn = crate::ids::OsEntropy::draw_256()?;
    let hex: String = drawn.expose()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("grapt_gw_{hex}"))
}

/// Run `work` in one transaction and commit it. `None` when the caller left
/// while `BEGIN IMMEDIATE` waited for the lock: the work never ran.
///
/// The work holds the whole connection, so it runs under one savepoint. If
/// no transaction is open when it returns, or the savepoint cannot be
/// released or rolled back to, the work ended the transaction itself (by
/// `COMMIT`, `ROLLBACK` or `ON CONFLICT ROLLBACK`, perhaps followed by a
/// new `BEGIN`): what it left behind is unknown, nothing it minted is
/// published, and the open transaction, if any, is rolled back by the
/// caller. A panic while committing is unknown too.
fn transact<F, R, E>(
    store: &mut EventStore,
    durability: Durability,
    work: F,
    abandoned: impl Fn() -> bool,
) -> Option<Result<Committed<R>, WriteFailure<E>>>
where
    F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E>,
{
    let unknown = || Some(Err(WriteFailure::Gateway(GatewayError::OutcomeUnknown)));
    let witness = match witness() {
        Ok(witness) => witness,
        Err(error) => return Some(Err(WriteFailure::Gateway(error))),
    };
    let begun = match durability {
        Durability::Full => store.governed_transaction(),
        Durability::Normal => store.stream_transaction(),
    };
    let tx = match begun {
        Ok(tx) => tx,
        Err(error) => return Some(Err(WriteFailure::Gateway(GatewayError::sqlite(&error)))),
    };
    if abandoned() {
        return None;
    }
    if let Err(error) = tx.execute_batch(&format!("SAVEPOINT {witness}")) {
        return Some(Err(WriteFailure::Gateway(GatewayError::sqlite(&error))));
    }
    let ran = catch_unwind(AssertUnwindSafe(|| work(&tx)));
    if tx.is_autocommit() {
        return unknown();
    }
    let failure = match ran {
        Ok(Ok(value)) => {
            if tx
                .execute_batch(&format!("RELEASE SAVEPOINT {witness}"))
                .is_err()
            {
                return unknown();
            }
            return match catch_unwind(AssertUnwindSafe(|| tx.commit())) {
                Ok(Ok(notices)) => Some(Ok(Committed { value, notices })),
                Ok(Err(error)) => Some(Err(WriteFailure::Gateway(GatewayError::sqlite(&error)))),
                Err(_) => unknown(),
            };
        }
        Ok(Err(error)) => WriteFailure::Refused(error),
        Err(_) => WriteFailure::Gateway(GatewayError::Panicked),
    };
    if tx
        .execute_batch(&format!("ROLLBACK TO SAVEPOINT {witness}"))
        .is_err()
    {
        return unknown();
    }
    // Dropping the transaction rolls it back; the caller then checks the
    // connection is back in autocommit.
    Some(Err(failure))
}

pub(super) struct Exclusive<F, R> {
    work: F,
    reply: ExclusiveReply<R>,
}

pub(super) enum ExclusiveReply<R> {
    Async(oneshot::Sender<Result<R, GatewayError>>),
    Blocking(SyncSender<Result<R, GatewayError>>),
}

impl<F, R> Exclusive<F, R> {
    pub(super) fn new(work: F, reply: ExclusiveReply<R>) -> Self {
        Self { work, reply }
    }
}

impl<F, R> Run for Exclusive<F, R>
where
    F: FnOnce(&mut EventStore) -> R + Send + 'static,
    R: Send + 'static,
{
    fn run(self: Box<Self>, store: &mut EventStore) -> Result<(), String> {
        let Self { work, reply } = *self;
        if matches!(&reply, ExclusiveReply::Async(reply) if reply.is_closed()) {
            return Ok(());
        }
        let (answer, left) = run_exclusive(store, work);
        Self::reply_with(reply, answer);
        left
    }

    fn refuse(self: Box<Self>, error: GatewayError) {
        let Self { reply, .. } = *self;
        Self::reply_with(reply, Err(error));
    }
}

impl<F, R> Exclusive<F, R> {
    fn reply_with(reply: ExclusiveReply<R>, answer: Result<R, GatewayError>) {
        match reply {
            ExclusiveReply::Async(reply) => {
                let _ = reply.send(answer);
            }
            ExclusiveReply::Blocking(reply) => {
                let _ = reply.send(answer);
            }
        }
    }
}
