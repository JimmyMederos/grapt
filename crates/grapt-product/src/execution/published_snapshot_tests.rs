//! Witnesses for per-Session catalog snapshot custody.
//!
//! Executions run concurrently, so these interleave two Sessions in the exact
//! order a single latest-wins slot got wrong.

use super::*;

fn session(raw: &str) -> SessionId {
    match raw.parse() {
        Ok(session) => session,
        Err(_) => panic!("{raw:?} must be a usable session id"),
    }
}

fn catalog(name: &str) -> Arc<grapt_extensions::mcp::PublishedTools> {
    Arc::new(grapt_extensions::mcp::PublishedTools {
        definitions: vec![grapt_provider::ToolDefinition {
            input_format: grapt_provider::ToolInputFormat::Json,
            name: name.to_owned(),
            description: None,
            input_schema: "{}".to_owned(),
        }],
        ..Default::default()
    })
}

fn names(published: &grapt_extensions::mcp::PublishedTools) -> Vec<&str> {
    published
        .definitions
        .iter()
        .map(|definition| definition.name.as_str())
        .collect()
}

/// Executions run CONCURRENTLY. This interleaves two Sessions in the exact
/// order a single latest-wins slot got wrong: A snapshots, B snapshots
/// over it, and only then does A read.
///
/// Under the old shared slot A would have planned against B's catalog —
/// a model offered a server the user never configured for that project,
/// and a call bound to the wrong authority.
#[test]
fn two_sessions_snapshotting_out_of_order_each_read_their_own_catalog() {
    let snapshots = PublishedSnapshots::default();
    let (a, b, c, d) = (
        session("ses_aaaaaaaaaaaaaaaaaaaaaaaaaa"),
        session("ses_bbbbbbbbbbbbbbbbbbbbbbbbbb"),
        session("ses_cccccccccccccccccccccccccc"),
        session("ses_dddddddddddddddddddddddddd"),
    );

    snapshots.set(&a, catalog("alpha_tool"));
    snapshots.set(&b, catalog("beta_tool"));
    // D never snapshotted: check while B's populated catalog is latest so a
    // latest-wins bug cannot hide behind C's explicit empty snapshot.
    assert!(snapshots.get(&d).definitions.is_empty());
    // C's configuration could not be read: its explicit empty catalog is
    // honest for C and says nothing about A or B.
    snapshots.set(&c, Arc::default());

    assert_eq!(names(&snapshots.get(&a)), vec!["alpha_tool"]);
    assert_eq!(names(&snapshots.get(&b)), vec!["beta_tool"]);
    assert!(snapshots.get(&c).definitions.is_empty());
}

/// The guard removes the snapshot however the execution ends, so a later
/// run cannot inherit a catalog it never took.
#[test]
fn a_snapshot_does_not_outlive_its_execution() {
    let snapshots = PublishedSnapshots::default();
    let a = session("ses_aaaaaaaaaaaaaaaaaaaaaaaaaa");
    snapshots.set(&a, catalog("alpha_tool"));
    {
        let _guard = PublishedSnapshotGuard {
            snapshots: snapshots.clone(),
            session: a.clone(),
        };
        assert_eq!(names(&snapshots.get(&a)), vec!["alpha_tool"]);
    }
    assert!(
        snapshots.get(&a).definitions.is_empty(),
        "the snapshot is gone once the execution's guard drops"
    );
}
