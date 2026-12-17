use crate::event::AggregateId;
use crate::persistence::election::WriterOwnerId;
use crate::persistence::governed::WriteGate;
use grapt_types::{EventSeq, IdAuthority, SessionId, WriterEpoch};
use rusqlite::Connection;
use std::collections::{HashMap, VecDeque};

pub mod read_pool;

/// Writable event store. Opening stamps the engine epoch (first-contact law):
/// an oracle-era file becomes Rust-owned; a foreign epoch refuses.
///
/// # Writer identity is store-owned
///
/// Each instance mints its own [`WriterOwnerId`] and remembers the epochs it
/// was elected for. Consumers pass no epoch through their public signatures:
/// a service obtains [`super::FencedWriter`] from the store it already owns. Two
/// instances open on one file are two owners and fence each other, which is
/// how the stale-writer refusal is proven without simulating a second process.
///
/// # Governed writes
///
/// The connection carries an installed denial for the four governed tables
/// (`event`, `event_sequence`, `aggregate_writer`, `engine_epoch`). Consumers
/// reach it only through `GovernedTransaction`; the store's own governed
/// statements run one at a time through this instance's `WriteGate`.
///
/// `governed` and `WriteGate` are crate-private and are named here as plain
/// code text, not links: a public item's documentation may not link to what its
/// readers cannot reach.
#[derive(Debug)]
pub struct EventStore {
    pub(in crate::persistence) readers: std::sync::OnceLock<Option<read_pool::ReadPool>>,
    pub(in crate::persistence) timing:
        Option<std::sync::Arc<dyn grapt_types::timing::TimingObserver>>,
    pub(super) conn: Connection,
    pub(super) owner: WriterOwnerId,
    /// Epochs obtained by an explicit [`EventStore::elect_writer`] call. Append
    /// reads this map; it never writes it, so no append can elect.
    pub(super) held: HashMap<AggregateId, WriterEpoch>,
    /// Recent creation boundaries owned by this writer. Eviction and restart
    /// both disable rollback for that Session.
    creations: VecDeque<(SessionId, EventSeq)>,
    /// This connection's governed-write denial and the only lift for it.
    pub(super) gate: WriteGate,
    pub(in crate::persistence) commit_executor:
        Option<std::sync::Arc<dyn crate::commit_executor::CommitExecutor>>,
    /// The file this writer opened; see [`FileBinding`]. Declared after
    /// `conn`, so the connection closes before the descriptor it relies on.
    pub(in crate::persistence) file: FileBinding,
    pub(in crate::persistence) read_projection:
        Option<std::sync::Arc<dyn crate::commit_projection::CommittedReadProjection>>,
}

impl EventStore {
    /// Installs the governed-write denial and hands back the finished store.
    ///
    /// Called AFTER `stamp_and_prepare`, and that order is the law: stamping
    /// writes `engine_epoch` and schema preparation creates the governed tables,
    /// both of which the denial refuses. They are the store's own first-contact
    /// statements and complete before any consumer can hold the store, so the
    /// window they run in is not reachable from outside this function.
    pub(in crate::persistence) fn guarded(
        mut conn: Connection,
        ids: &dyn IdAuthority,
    ) -> rusqlite::Result<Self> {
        let gate = WriteGate::new();
        gate.install(&mut conn)?;
        Ok(Self {
            readers: std::sync::OnceLock::new(),
            conn,
            owner: WriterOwnerId::mint(ids),
            held: HashMap::new(),
            creations: VecDeque::new(),
            gate,
            timing: None,
            read_projection: None,
            commit_executor: None,
            file: FileBinding::Unbound("this store was not opened through a writer path"),
        })
    }

    pub fn remember_creation(&mut self, session: &SessionId, seq: EventSeq) {
        const MAX_RECENT: usize = 1024;
        if self.creations.len() == MAX_RECENT {
            self.creations.pop_front();
        }
        self.creations.push_back((session.clone(), seq));
    }

    pub fn creation_seq(&self, session: &SessionId) -> Option<EventSeq> {
        self.creations
            .iter()
            .rev()
            .find(|(id, _)| id == session)
            .map(|(_, seq)| *seq)
    }

    /// Applies to election and domain transactions opened after installation.
    /// Unconfigured stores execute inline, including current-thread test hosts.
    pub fn install_commit_executor(
        &mut self,
        executor: std::sync::Arc<dyn crate::commit_executor::CommitExecutor>,
    ) {
        self.commit_executor = Some(executor);
    }

    /// Reconstructs before serving, then observes this store's governed commits.
    /// A projection cannot refuse startup or a durable write on capacity grounds.
    pub fn install_read_projection(
        &mut self,
        projection: std::sync::Arc<dyn crate::commit_projection::CommittedReadProjection>,
    ) {
        projection.prepare(self.connection()).publish();
        self.read_projection = Some(projection);
    }
}

/// The file a writer opened, held open so independent connections can be
/// bound to it rather than to whatever its path names later.
#[derive(Debug)]
pub(in crate::persistence) enum FileBinding {
    Bound(crate::persistence::migration_engine::authority::DatabaseFileHandle),
    /// Why there is no bound file. A store that needs one refuses with this.
    Unbound(&'static str),
}

impl EventStore {
    /// The file this store holds open, when it holds one.
    pub(in crate::persistence) fn bound_file(
        &self,
    ) -> Option<&crate::persistence::migration_engine::authority::DatabaseFileHandle> {
        match &self.file {
            FileBinding::Bound(handle) => Some(handle),
            FileBinding::Unbound(_) => None,
        }
    }

    pub(in crate::persistence) fn with_read_only<R>(
        &self,
        read: impl FnOnce() -> R,
    ) -> rusqlite::Result<R> {
        let mut query_only = QueryOnly::enable(&self.conn)?;
        // SQLite authorizes at prepare time. A cached writer statement must
        // be prepared again under the read scope before it can run here.
        self.conn.flush_prepared_statement_cache();
        let result = {
            let _scope = self.gate.read_only();
            read()
        };
        query_only.restore()?;
        Ok(result)
    }

    /// Accounting shares the enclosing pooled pin and owns its query budget.
    pub fn pooled_read_snapshot(
        &mut self,
    ) -> Result<crate::read_snapshot::ReadSnapshot<'_>, crate::read_snapshot::ReadSnapshotError>
    {
        crate::read_snapshot::ReadSnapshot::pooled(&mut self.conn, &self.gate)
    }
}

/// `query_only` also bars writes from statements prepared before the scope.
struct QueryOnly<'a>(Option<&'a Connection>);

impl<'a> QueryOnly<'a> {
    fn enable(conn: &'a Connection) -> rusqlite::Result<Self> {
        if conn.pragma_query_value(None, "query_only", |row| row.get::<_, bool>(0))? {
            return Ok(Self(None));
        }
        conn.pragma_update(None, "query_only", true)?;
        Ok(Self(Some(conn)))
    }

    fn restore(&mut self) -> rusqlite::Result<()> {
        if let Some(conn) = self.0 {
            conn.pragma_update(None, "query_only", false)?;
            self.0 = None;
        }
        Ok(())
    }
}

impl Drop for QueryOnly<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

impl Drop for EventStore {
    fn drop(&mut self) {
        // In rusqlite 0.41, dropping a Connection with both an active
        // rollback_hook and an open transaction frees the hook closure before
        // sqlite3_close rolls back the transaction, causing a SIGSEGV. Clear
        // registered hooks before `self.conn` drops.
        let _ = self.conn.rollback_hook::<fn()>(None);
        let _ = self.conn.commit_hook::<fn() -> bool>(None);
    }
}
