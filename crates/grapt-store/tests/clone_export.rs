//! Acceptance: run the canonical exporter over BOTH state classes on the REAL
//! frozen clone and reproduce the D1 evidence report's row counts
//! (fixtures/rust-reconstruction/DB_EVIDENCE_D1_2026-08-08.md §2/§5).
//! The clone is opened READ-ONLY — the exporter must never stamp or mutate
//! evidence. Skips loudly when the evidence drive is absent.

use rusqlite::{Connection, OpenFlags};
#[path = "../../../test-support/evidence.rs"]
mod evidence;

#[test]
#[ignore = "evidence-bearing: needs the frozen clone; run `cargo test -p grapt-store -- --include-ignored` on the evidence machine"]
fn exports_both_state_classes_and_reproduces_d1_row_counts() {
    let path = evidence::frozen_clone();
    let conn = match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(e) => panic!("read-only open of the frozen clone failed: {e}"),
    };
    let export = match grapt_store::export_canonical(&conn) {
        Ok(e) => e,
        Err(e) => panic!("canonical export failed: {e}"),
    };

    assert_table_rows(
        &export.event_replayable,
        &[
            ("session", 305),
            ("session_message", 5_844),
            ("session_pending", 2),
            ("permission_request", 43),
            ("form_request", 2),
            ("instruction_blob", 309),
            ("instruction_entry", 82),
            ("instruction_state", 253),
        ],
    );
    assert_table_rows(
        &export.mutable_only,
        &[
            ("subagent_operation", 11),
            ("permission", 45),
            ("kv", 1),
            ("credential", 4),
            ("project", 3),
            ("project_directory", 77),
            ("effective_graph", 22),
            ("workspace", 0),
            ("message", 0),
            ("part", 0),
        ],
    );

    // The event log digest covers every event and is non-empty/deterministic.
    assert_eq!(export.event_log.rows, 69_740);
    assert!(!export.event_log.digest_hex.is_empty());
    let again = match grapt_store::export_canonical(&conn) {
        Ok(e) => e,
        Err(e) => panic!("second export failed: {e}"),
    };
    assert_eq!(
        again.event_log.digest_hex, export.event_log.digest_hex,
        "deterministic digest"
    );

    // Evidence hygiene: the read-only open cannot have stamped the clone.
    let user_version: u32 = match conn.query_row("PRAGMA user_version", [], |r| r.get(0)) {
        Ok(v) => v,
        Err(e) => panic!("user_version read failed: {e}"),
    };
    assert_eq!(
        user_version, 0,
        "the frozen clone remains TS-era (never stamped)"
    );
}

fn assert_table_rows(actual: &[grapt_store::TableDigest], expected: &[(&str, u64)]) {
    for &(table, count) in expected {
        let digest = actual
            .iter()
            .find(|digest| digest.table == table)
            .unwrap_or_else(|| panic!("digest missing for {table}"));
        assert_eq!(digest.rows, count, "{table}");
    }
}
