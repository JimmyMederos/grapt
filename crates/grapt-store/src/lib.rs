//! Durable event store. Read side first: the Rust engine's FIRST contact with
//! a real database is read-only audit (spec §"Database transition" rule 1) —
//! open an oracle-era database, decode every event through the strict codec, and
//! prove the replay preconditions hold before any write path exists.

pub mod artifact;
pub mod event;
#[cfg(test)]
#[path = "../tests/support/fixed_authorities.rs"]
mod fixed_authorities;
#[cfg(test)]
#[path = "../../../test-support/test_clock.rs"]
mod test_clock;
#[cfg(test)]
#[path = "../../../test-support/tmp_guard.rs"]
mod tmp_guard;
#[cfg(feature = "forms")]
/// Form blocker domain. The blocker machine lives in `grapt-types`; this
/// module owns the form event vocabulary, strict decoding, and write-side service.
///
/// CONTRAST WITH PERMISSION (contract §"Permission and Form blocker
/// lifecycle"): form suspension is NON-TERMINAL. A form may be answered or
/// cancelled AFTER suspension or a service replacement — there is no
/// `NotLive` refusal for a direct reply to a suspended form. That asymmetry
/// is the whole reason Permission and Form are separate services over shared
/// laws rather than one generic blocker.
pub mod form {
    pub mod answer;
    pub mod catalog;
    pub mod date;
    pub mod elicitation;
    pub mod event;
    pub mod global;
    pub mod global_catalog;
    pub mod service;

    pub use event::{FormEvent, FormEventError};
    pub use service::{FormError, FormService};
}

// Keep the persistence sources at their existing filesystem paths while
// restricting internal database authority to this module and its descendants.
#[path = "."]
mod persistence {
    /// The durable attempt receipt. Public so a consumer can name the record and
    /// the injected byte ceiling; every WRITE stays behind
    /// [`write::EventStore`]'s governed methods, so there is no consumer route to
    /// the table's own statements.
    mod append;
    pub mod attempt_receipt;
    pub mod audit;
    mod bound_database;
    /// The named production clock adapter. Public for the same reason [`ids`] is:
    /// a caller that wants [`migration::apply_with_clock`] must be able to name the
    /// production authority.
    pub mod clock;
    pub mod compaction;
    /// The content references a durable database carries, read with zero
    /// payload bytes, so pre-bind carry admission can decide completeness.
    pub mod content_refs;
    pub mod decode;
    /// The bounded durable capture page behind an interest-bound cursor.
    /// [`EventStore`] owns the read, and `grapt_types` owns the cursor contract.
    pub mod event_feed;
    pub mod event_publication;
    /// Store-owned injection of durable rows no admission would accept, for
    /// cross-crate counterexample fixtures. The write-chokepoint gate pins its
    /// consumers to the reviewed fixture files; see the module for the law.
    pub mod fixture_rows;
    mod form_fact;
    mod mail_fact;
    pub mod operation_mail;
    pub mod provider_attempt_accounting;
    pub use form_fact::DecodedFormFact;
    /// Composition selects scheduling; the durable store stays synchronous.
    pub mod commit_executor {
        use std::fmt::Debug;

        /// Runs the borrowed commit work synchronously, exactly once, before returning.
        /// It cannot detach work or substitute a result. Runtime adapters may release
        /// their scheduler core while the same thread owns the transaction.
        pub trait CommitExecutor: Debug + Send + Sync {
            fn execute(&self, work: &mut dyn FnMut());
        }
    }
    /// Optional read acceleration with the same commit boundary as durable facts.
    ///
    /// Preparation sees the writer's transaction. Publication is infallible and
    /// occurs only after COMMIT succeeds, before the mutation returns. Implementors
    /// must prepare bounded immutable data, represent preparation failure as an
    /// unavailable accelerator, and retain no connection or transaction borrow.
    #[path = "."]
    pub mod commit_projection {
        use std::fmt::Debug;

        use crate::event::EventKind;
        /// The borrowed connection already exposed by the store's query interface.
        /// Naming the callback's argument does not require a new consumer dependency.
        pub use rusqlite::Connection as ProjectionConnection;

        /// A fully allocated candidate; publication must only replace shared read data.
        pub trait PreparedReadProjection: Debug + Send {
            fn publish(self: Box<Self>);
        }

        #[cfg(test)]
        #[path = "commit_projection_tests.rs"]
        mod tests;

        /// Domain queries stay with their owner; the store owns commit ordering.
        pub trait CommittedReadProjection: Debug + Send + Sync {
            fn affected(&self, kind: EventKind) -> bool;
            fn prepare(&self, connection: &ProjectionConnection)
                -> Box<dyn PreparedReadProjection>;
        }
    }
    /// Writer election and fencing. The MODULE is private: `elect`, `fence` and
    /// `current` are the store's own authority and a consumer that could call them
    /// would be reaching past the [`GovernedTransaction`] chokepoint. Only the
    /// public vocabulary is re-exported below.
    mod election;
    pub mod epoch;
    pub mod export;
    /// The async writer gateway: one OS thread owns the writer store and commits
    /// grouped closures; reads run on independent WAL snapshots.
    pub mod gateway;
    mod governed;
    pub mod history_visibility;
    /// The named production identity adapter. Public because a caller that wants
    /// [`write::EventStore::open_with_ids`] must be able to name the production
    /// authority, and because the seed error is part of the store's typed open
    /// failure surface.
    pub mod ids;
    pub mod log;
    /// The durable seat mailbox. Public so a consumer can name the page and its
    /// bounds; every WRITE stays behind [`write::EventStore`]'s governed methods,
    /// so there is no consumer route to the table's own statements.
    pub mod mailbox;
    pub mod mcp_credential;
    /// Public migration API surface: contract types, backup-first migration runner,
    /// read-only preflight, and bound-database handle.
    pub mod migration {
        pub use crate::persistence::bound_database::{BoundDatabaseError, BoundDatabaseFile};
        pub use crate::persistence::migration_contract::{
            Migration, MigrationError, MigrationStepError,
        };
        pub use crate::persistence::migration_engine::{
            apply, apply_with_clock, BackupReceipt, MigrationOutcome,
        };

        /// The read-only classification of a store before any migration: its
        /// vocabulary, and the identity-checked entry points that never retain a
        /// handle on the file.
        pub mod preflight {
            pub use crate::persistence::migration_engine::authority::{
                preflight_metadata_read_only, preflight_read_only,
            };
            pub use crate::persistence::migration_engine::preflight::*;
        }
    }
    mod migration_contract;
    mod migration_engine;
    /// The production migration set. Public so an operator-facing caller can name
    /// what [`write::EventStore::migrate`] applies, and so a witness can assert the
    /// set's identities rather than trust a count.
    pub mod migrations;
    pub mod notify;
    mod owned_open;
    mod permission_revocation;
    /// Durable compatibility state whose canonical owner is the store: plugin-owned
    /// integration credentials and the oracle-compatible web-search selection.
    pub mod plugin_compatibility;
    pub mod projection;
    pub mod purge;
    /// The between-migrations quarantine marker and its read-only inspection.
    pub mod quarantine;
    pub use write::read_pool;
    pub mod read_snapshot;
    pub mod replay;
    mod retired_campaign;
    pub mod session_event_queries;
    /// Raw persistence and SQLite resource controls for the session-list projection.
    ///
    /// `grapt-session` owns list meaning. This module owns only the schema that a
    /// production migration must create/verify and the deterministic SQLite VM-step
    /// guard used by synchronous readers. Keeping this module free of
    /// `grapt-session` preserves the ruled dependency direction.
    pub mod session_list {
        #[cfg(test)]
        use rusqlite::Connection;
        #[cfg(test)]
        use sha2::{Digest, Sha256};

        pub const SESSION_LIST_PROJECTION: crate::ProjectionId =
            crate::ProjectionId::new("session-list-v1");
        pub const MAX_IMPORTED_ROWS: usize = 1_000_000;
        pub const IMPORT_BATCH_ROWS: usize = 512;
        pub const MAX_ROW_TEXT_BYTES: usize = 262_144;
        pub const MAX_SQLITE_VM_STEPS: u64 = 1_000_000;
        /// Step allowance the open/restart integrity scan may spend per imported row.
        ///
        /// It is a declared allowance, not a measured constant: it is chosen far above
        /// the opcode cost of one row of the joined scan so that every database inside
        /// the declared import maximum verifies, while a pathological or adversarial
        /// database still stops instead of scanning without end.
        pub const OPEN_VERIFY_STEPS_PER_ROW: u64 = 512;
        /// Total bound for the open/restart integrity scan.
        ///
        /// The scan moved OFF the per-request path, so it needs a bound of its own —
        /// a database is untrusted input, and "bounded on the request path, unbounded
        /// at open" would simply relocate the unbounded work rather than remove it.
        pub const MAX_OPEN_VERIFY_VM_STEPS: u64 =
            MAX_IMPORTED_ROWS as u64 * OPEN_VERIFY_STEPS_PER_ROW;

        const EMPTY_SHA256: &str =
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        const LEGACY_SOURCE: &str = "typescript-session-v1@42e4888cc0";

        mod budget;
        mod migration;
        pub use migration::SessionListImportError;
        mod schema;

        pub(in crate::persistence) use budget::DeferredVmBudget;
        pub use budget::{install_vm_budget, SqliteVmBudget, VmBudgetGuard};
        pub(in crate::persistence) use migration::{import_legacy, validate_legacy_source};
        pub(in crate::persistence) use schema::ensure_schema;
        pub use schema::{
            verify_projection_rows, verify_schema, verify_schema_shape, SessionListSchemaError,
        };

        #[cfg(test)]
        use migration::{feed_row, projected_domain, verify_import_postcondition, LegacyRow};
        #[cfg(test)]
        use schema::create_schema;

        #[cfg(test)]
        mod tests {
            use super::*;

            type TestResult = Result<(), Box<dyn std::error::Error>>;

            /// Builds a projection holding exactly the given rows, using the same
            /// column set the import writes.
            fn projection_with(
                rows: &[(&str, i64)],
            ) -> Result<Connection, Box<dyn std::error::Error>> {
                let mut conn = Connection::open_in_memory()?;
                let tx = conn.transaction()?;
                create_schema(&tx)?;
                for (id, updated_ms) in rows {
                    tx.execute(
                        "INSERT INTO session_list_projection
                            (session_id, project_id, workspace_id, parent_id, directory, title,
                             updated_ms, provenance_kind, provenance_digest, cutover_seq)
                         VALUES (?1, 'prj_a', NULL, NULL, '/work/a', 'title', ?2,
                                 'legacy-baseline', 'digest', -1)",
                        rusqlite::params![id, updated_ms],
                    )?;
                }
                tx.commit()?;
                Ok(conn)
            }

            /// The projected domain is what the source domain is compared against, so
            /// it must be computed with the SAME encoding — otherwise the comparison
            /// could only ever fail.
            #[test]
            fn the_projected_domain_reproduces_the_source_encoding_exactly() -> TestResult {
                let conn = projection_with(&[("ses_a", 5), ("ses_b", 6)])?;
                let (count, digest) = projected_domain(&conn)?;
                assert_eq!(count, 2);

                let mut hasher = Sha256::new();
                for (id, updated_ms) in [("ses_a", 5i64), ("ses_b", 6i64)] {
                    feed_row(
                        &mut hasher,
                        &LegacyRow {
                            id: id.to_owned(),
                            project_id: "prj_a".to_owned(),
                            workspace_id: None,
                            parent_id: None,
                            directory: "/work/a".to_owned(),
                            title: "title".to_owned(),
                            updated_ms,
                        },
                    );
                }
                assert_eq!(
                    digest,
                    format!("{:x}", hasher.finalize()),
                    "the projection digest must use the source row encoding"
                );
                Ok(())
            }

            /// A projection holding FEWER rows than the source recorded is an honest
            /// atomic failure. This is the shape a silently-truncating batch reader
            /// produces, and it is the reason the postcondition exists.
            #[test]
            fn a_short_projection_fails_the_import_postcondition() -> TestResult {
                let conn = projection_with(&[("ses_a", 5)])?;
                let (_, digest) = projected_domain(&conn)?;
                let Err(message) = verify_import_postcondition(&conn, 2, &digest) else {
                    panic!("a one-row projection cannot satisfy a two-row source domain");
                };
                assert!(
                    message.to_string().contains("postcondition failed")
                        && message.to_string().contains("2"),
                    "the failure must name the recorded source domain: {message}"
                );
                Ok(())
            }

            /// Same count, different content. A count-only postcondition would pass
            /// here, so the digest half is proven separately from the count half.
            #[test]
            fn a_content_divergent_projection_fails_the_import_postcondition() -> TestResult {
                let conn = projection_with(&[("ses_a", 5), ("ses_b", 6)])?;
                let (count, _) = projected_domain(&conn)?;
                let divergent = projection_with(&[("ses_a", 5), ("ses_b", 7)])?;
                let (_, divergent_digest) = projected_domain(&divergent)?;
                let verdict = verify_import_postcondition(&conn, count, &divergent_digest);
                assert!(
                    verdict.is_err(),
                    "an equal-count, unequal-content domain must still fail"
                );
                Ok(())
            }

            /// The control arm: an exactly-matching domain passes. Without this the
            /// two failure witnesses above could both be satisfied by a postcondition
            /// that refuses everything.
            #[test]
            fn an_exact_projection_satisfies_the_import_postcondition() -> TestResult {
                let conn = projection_with(&[("ses_a", 5), ("ses_b", 6)])?;
                let (count, digest) = projected_domain(&conn)?;
                verify_import_postcondition(&conn, count, &digest)?;
                Ok(())
            }
        }
    }
    /// Governed appends for the assistant message a Step produces: its identity,
    /// its ordered content items, and its usage observations.
    pub mod session_message;
    pub mod shell_schema;
    pub mod step_ended;
    pub mod step_failed;
    pub mod stored_terminal;
    /// Temporary storage stays in memory on every store connection. A statement
    /// journal or sort that outgrows SQLite's page cache otherwise spills to a
    /// temporary file on the system disk, wherever the database lives, and each
    /// spill stalls the connection on that disk.
    mod temp_store {
        use rusqlite::Connection;

        /// `PRAGMA temp_store` reads back 2 once this has run.
        pub(in crate::persistence) fn keep_in_memory(
            connection: &Connection,
        ) -> rusqlite::Result<()> {
            connection.pragma_update(None, "temp_store", "MEMORY")
        }

        #[cfg(test)]
        mod tests {
            use crate::{EventStore, OsRandomIds};
            use grapt_types::IdAuthority;
            use rusqlite::Connection;

            type TestResult = Result<(), Box<dyn std::error::Error>>;

            fn temp_store(connection: &Connection) -> rusqlite::Result<i64> {
                connection.pragma_query_value(None, "temp_store", |row| row.get(0))
            }

            #[test]
            fn writer_reader_and_snapshot_connections_keep_temporary_storage_in_memory(
            ) -> TestResult {
                let root = tempfile::tempdir()?;
                let path = root
                    .path()
                    .join(format!("{}.db", OsRandomIds::seed()?.mint().as_str()));
                let writer = EventStore::open(&path, "temp-store-fixture")?;
                assert_eq!(temp_store(writer.connection())?, 2, "writer");
                let pool = writer.read_pool()?.ok_or("a file store has a read pool")?;
                let lease = pool.checkout()?;
                assert_eq!(temp_store(lease.store().connection())?, 2, "read pool");
                drop(lease);
                let log = crate::log::EventLog::open_read_only(&path)?;
                let snapshot = log.read_only_connection()?;
                assert_eq!(temp_store(&snapshot)?, 2, "snapshot");
                Ok(())
            }
        }
    }
    mod timing;
    pub mod tool_terminal;
    pub mod write;
    mod write_error;
    mod write_model;

    pub use audit::{audit, AuditReport};
    pub use clock::SystemClock;
    pub use compaction::{
        CacheRebuild, CachedWindow, CompactionAttempt, CompactionError, CompactionOutcome,
    };
    pub use content_refs::{
        carried_content_refs, session_content_refs, CarryEnumerationBounds, ContentRefsError,
    };
    pub use decode::{DecodeError, DecodedEvent};
    pub use election::{Election, LostWriterState, WriterOwnerId};
    pub use epoch::{
        attribution_version_read_only, stamp_and_prepare, validate_read_only, EpochError,
        EpochOutcome,
    };
    pub use event_feed::{
        CapturePage, CaptureReadError, CaptureRow, MAX_CAPTURE_PAGE_BYTES, MAX_CAPTURE_PAGE_ROWS,
    };
    pub use export::{export_canonical, CanonicalExport, TableDigest};
    pub use ids::{InstanceSeedError, OsEntropy, OsRandomIds};
    // `GovernedTransaction` is the public surface of the write chokepoint.
    // The write gate, table vocabulary and lift guard stay inside persistence.
    pub use governed::GovernedTransaction;
    // Fixture-only durable injection through the store's own connection; the
    // write-chokepoint gate pins its consumers to the reviewed fixture files.
    pub use fixture_rows::{EventRow, FixtureRows};
    pub use log::EventLog;
    pub use migration::{
        apply as apply_migrations, apply_with_clock as apply_migrations_with_clock, BackupReceipt,
        BoundDatabaseError, BoundDatabaseFile, Migration, MigrationError, MigrationOutcome,
        MigrationStepError,
    };
    pub use migrations::ProductionMigrations;
    pub use quarantine::{MigrationQuarantine, QuarantineError};
    // The live-notice boundary. `PendingNotices` stays inside persistence:
    // holding one would be holding a notice for a fact that has not
    // committed, which is the exact state `CommittedNotices` exists to make
    // unreachable.
    pub use attempt_receipt::{
        AttemptReceiptReclaimed, AttemptReceiptRecord, AttemptReceiptReserved,
        AttemptRecordCeiling, AttemptSettlement, QuarantineReason, ReceiptQuarantined, RecoveryRow,
        RecoveryStep, ReserveInput, TerminalCoordinates,
    };
    pub use mailbox::remote::{
        HistoryRows, MailBindingExpectation, RemoteMailWakeClaim, RemoteMailWakeScan,
        RemoteMailboxAdmission, RemoteMailboxCheckpointPage, RemoteMailboxInput, RemoteMailboxPage,
        RemoteMailboxRecord, RemoteMailboxScope, MAX_REMOTE_MAIL_RECORD_BYTES,
    };
    pub use mailbox::{
        MailboxAcknowledged, MailboxAdmitted, MailboxConsumed, MailboxPage, MailboxPageEntry,
        MailboxUnreadableRow, MAX_MAILBOX_PAGE_BYTES, MAX_MAILBOX_PAGE_MESSAGES,
    };
    pub use migration::preflight::{
        preflight_metadata_read_only, preflight_read_only, preflight_with_walk_budget,
        BackupCapacity, BackupDirectory, BackupPermissions, CreateBackupFile, FutureBackup,
        MigrationPlan, Obstruction, StoreReadiness, Unreadable, WriteBackupFile,
    };
    pub use notify::{CommittedNotices, DurableNotice, Notifier, MAX_PENDING_NOTICES};
    pub use owned_open::{OwnedOpenAuthority, OwnedOpenError, OwnedOpenReceipt};
    pub use plugin_compatibility::{
        IntegrationCredentialRecord, IntegrationCredentialWrite, MAX_INTEGRATION_CREDENTIAL_BYTES,
        MAX_PLUGIN_COMPATIBILITY_ID_BYTES, WEBSEARCH_PROVIDER_KEY,
    };
    pub use projection::{ProjectionId, ProjectionStatus};
    pub use replay::{ConsistencyReport, ReplayFold};
    pub use write::owned_open::OwnedEventStore;
    pub use write::EventStore;
    pub use write_error::{sqlite_storage_failure, ElectionError, ProjectorError, WriteError};
    pub use write_model::{AppendInput, Appended, CaughtUp, FencedWriter, HeldWriters, Projector};
}

pub use event::{agent_message, session_tool_identity, AggregateId};
pub use persistence::*;
