//! Completeness refuses partial configuration generations.

use crate::support;

use grapt_config::{
    admit, discover, ConfigLedger, DeterministicSourceReader, DiscoveryPlan, IncompleteLedger,
};
use support::custom_bounds;
use support::source_support::{abs, custom_source_bounds, file_name, identity};

const CONFIG: &str = "config.jsonc";

fn plan() -> DiscoveryPlan {
    DiscoveryPlan::new(
        identity(&["project", "child"]),
        Some(identity(&["global"])),
        file_name(CONFIG),
    )
}

fn global_path() -> std::path::PathBuf {
    abs(&["global", CONFIG])
}

fn child_path() -> std::path::PathBuf {
    abs(&["project", "child", CONFIG])
}

fn raw_ledger(reader: &DeterministicSourceReader) -> ConfigLedger {
    let census = match discover(
        &plan(),
        reader,
        custom_source_bounds(1024 * 1024, 2, 64, 4096),
    ) {
        Ok(census) => census,
        Err(refusal) => panic!("discovery refused: {refusal}"),
    };
    match admit(&census, custom_bounds(1024 * 1024, 32, 64, 32, 10_000)) {
        Ok(ledger) => ledger,
        Err(refusal) => panic!("the ledger refused: {refusal}"),
    }
}

/// The invalid contributor stays on the ledger and prevents completion.
#[test]
fn an_invalid_nearer_document_prevents_completion() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"a": 1}"#.to_vec())
        .with_file(&child_path(), b"{ not json".to_vec());

    let ledger = raw_ledger(&reader);
    assert_eq!(
        ledger.entries().len(),
        2,
        "both captures must be on the ledger"
    );
    assert_eq!(
        ledger.invalid().count(),
        1,
        "precondition: exactly one capture failed to decode"
    );

    // The weaker document is admissible on its own. An incomplete generation
    // would silently expose the global file the author had overridden.
    let admitted: Vec<_> = ledger.admitted().collect();
    assert_eq!(admitted.len(), 1);

    let refusal = match ledger.complete() {
        Ok(_) => panic!("a ledger carrying an invalid contributor must not complete"),
        Err(refusal) => refusal,
    };

    let IncompleteLedger::InvalidContributors { invalid, total, .. } = &refusal else {
        panic!("the refusal must name the invalid contributor, found {refusal:?}");
    };
    assert_eq!(*invalid, 1);
    assert_eq!(*total, 2);

    // The strongest offender is the NEAREST slot, which is the one whose
    // silent omission would have promoted the global file to authoritative.
    assert!(
        refusal.strongest_rank()
            > raw_ledger(&reader)
                .admitted()
                .map(|entry| entry.rank().value())
                .max()
                .unwrap_or_default(),
        "the undecodable document outranks the one that would have been exposed"
    );
}

/// An unreadable slot prevents completion even if every capture decoded.
#[test]
fn an_unreadable_nearer_document_prevents_completion() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"a": 1}"#.to_vec())
        .with_unreadable_file(&child_path(), std::io::ErrorKind::PermissionDenied);

    let ledger = raw_ledger(&reader);
    assert_eq!(
        ledger.invalid().count(),
        0,
        "precondition: nothing FAILED TO DECODE; the slot could not be read at all"
    );
    assert_eq!(
        ledger.admitted().count(),
        1,
        "precondition: the readable document did become a contributor"
    );

    let refusal = match ledger.complete() {
        Ok(_) => panic!("an obstructed slot must not complete"),
        Err(refusal) => refusal,
    };
    assert!(
        matches!(refusal, IncompleteLedger::Obstructed { .. }),
        "found {refusal:?}"
    );
}
