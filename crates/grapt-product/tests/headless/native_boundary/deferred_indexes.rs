//! A store from before the mailbox scan indexes starts within the launch
//! window and gains both indexes after readiness, not at open.
#![cfg(target_os = "linux")]
use super::*;

/// The deferred mailbox indexes present on the store, read beside the service.
fn scan_indexes(root: &Path) -> i64 {
    rusqlite::Connection::open_with_flags(
        root.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .and_then(|store| {
        store.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name IN ('mailbox_message_open_idx','mailbox_message_debt_idx')",
            [],
            |row| row.get(0),
        )
    })
    .unwrap_or_else(|error| panic!("index listing unreadable: {error}"))
}

/// Admit, settle and consume `count` remote mails for a fixture identity:
/// the finished history an older seat's mailbox holds.
fn seed_history(root: &Path, count: usize) -> TestResult {
    use grapt_store::{RemoteMailboxInput, RemoteMailboxScope};
    use grapt_types::remote_mail::*;
    use grapt_types::{MailboxBody, ProtocolVersion, SeatMessageKind, SeatRecipientId};
    let scope = RemoteMailboxScope {
        projects: ProjectPair::new(
            SourceProjectId::try_new("native-fixture")?,
            TargetProjectId::try_new("native-fixture")?,
        ),
        principal: SourcePrincipalId::try_new("agt_native_fixture")?,
        recipient: SeatRecipientId::try_new("agt_native_fixture")?,
    };
    let mut store = EventStore::open(&root.join("database.sqlite3"), "idle-cpu-seed")?;
    let tx = store.governed_transaction()?;
    for index in 0..count {
        let input = RemoteMailboxInput {
            scope: scope.clone(),
            protocol: ProtocolVersion::new("remote-seat-mail-transport/v1").ok_or("protocol")?,
            source_message: RemoteMailboxMessageId::try_new(format!("history-{index}"))?,
            source_binding: SourceBindingId::try_new("bind-native")?,
            source_cursor: ExclusiveSourceCursor::try_new(format!("cursor-history-{index}"))?,
            sender: SourcePrincipalId::try_new("pilot")?,
            kind: SeatMessageKind::Handoff,
            body: MailboxBody::new(format!("finished history mail {index}"))?,
            source_created: SourceTimestamp::try_new("2026-10-13T00:00:00.000Z")?,
            refs: Vec::new(),
            supersedes: None,
            superseded_by: None,
            archive: SourceArchiveDisposition::Active,
            attention: MailAttention::Wake,
        };
        let ack = EventStore::admit_remote_mailbox_within(&tx, &scope, &input)?.ack;
        EventStore::settle_remote_mailbox_delivery_within(
            &tx,
            &scope,
            &ack,
            Some(SecondaryProjectionState::Posted),
        )?;
        EventStore::consume_remote_mailbox_within(&tx, &scope, ack.local_message())?;
    }
    tx.commit()?.discard();
    Ok(())
}

#[test]
fn a_store_from_before_the_scan_indexes_gains_them_after_readiness() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("deferred-indexes");
    let _root_cleanup = super::super::terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 90_000);
    let provider = ProviderFixture::start(Vec::new());
    let mut first = process_fixture::spawn_controlled(&root, provider.address);
    let _address = await_ready(&root, &mut first);
    first.stop_cleanly(&root)?;
    seed_history(&root, 10_000)?;
    // The shape a build from before the scan indexes left behind.
    rusqlite::Connection::open(root.join("database.sqlite3"))?.execute_batch(
        "DROP INDEX IF EXISTS mailbox_message_open_idx; DROP INDEX IF EXISTS mailbox_message_debt_idx;",
    )?;
    assert_eq!(scan_indexes(&root), 0);
    // await_ready's bound is the launcher's own 30 s window.
    let mut second = process_fixture::spawn_controlled(&root, provider.address);
    let _address = await_ready(&root, &mut second);
    let built = PollDeadline::within(Duration::from_secs(30));
    while scan_indexes(&root) < 2 {
        assert!(
            built.pending(),
            "the scan indexes were not built after readiness"
        );
        thread::sleep(Duration::from_millis(50));
    }
    second.stop_cleanly(&root).map_err(Into::into)
}
