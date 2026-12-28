//! Ordered contribution: which documents speak to a path, in what order, and
//! where each one came from.
//!
//! The load-bearing witness in this file is
//! [`two_contributors_at_one_path_are_reported_separately_and_never_merged`].
//! Merging and ordered contribution agree on every fixture where only one
//! document authors a path, so only a witness whose two documents author
//! DIFFERENT keys under one path can tell them apart. A merging implementation
//! answers such a lookup with one combined object; this crate answers with two
//! contributions and lets the domain fold decide, because deciding it here
//! would be deciding it without knowing what the setting means.

use crate::support;

use grapt_config::{
    admit, discover, CompleteLedger, ConfigValue, DeterministicSourceReader, DiscoveryPlan,
    Resolution, SourceSlot,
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

fn parent_path() -> std::path::PathBuf {
    abs(&["project", CONFIG])
}

fn child_path() -> std::path::PathBuf {
    abs(&["project", "child", CONFIG])
}

fn complete(reader: &DeterministicSourceReader) -> CompleteLedger {
    let census = discover(
        &plan(),
        reader,
        custom_source_bounds(1024 * 1024, 2, 64, 4096),
    )
    .unwrap_or_else(|error| panic!("discovery refused: {error}"));
    admit(&census, custom_bounds(1024 * 1024, 32, 64, 32, 10_000))
        .unwrap_or_else(|error| panic!("admission refused: {error}"))
        .complete()
        .unwrap_or_else(|error| panic!("the ledger is incomplete: {error}"))
}

/// Every integer contributed at `path`, weakest contributor first.
fn numbers_at(resolution: &Resolution<'_>, path: &[&str]) -> Vec<i64> {
    resolution
        .contributions_at(path)
        .iter()
        .map(|contribution| {
            contribution
                .value()
                .as_number()
                .and_then(|number| number.as_i64())
                .unwrap_or_else(|| panic!("expected an exact integer at {path:?}"))
        })
        .collect()
}

/// Contributions arrive weakest-first, and the nearest slot is LAST.
///
/// The order is the whole product: a caller folding front-to-back gets
/// nearest-wins without this crate having decided that for it.
#[test]
fn contributions_arrive_weakest_first_with_the_nearest_slot_last() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"model": 1}"#.to_vec())
        .with_file(&parent_path(), br#"{"model": 2}"#.to_vec())
        .with_file(&child_path(), br#"{"model": 3}"#.to_vec());

    let ledger = complete(&reader);
    let resolution = grapt_config::resolve(&ledger);

    assert_eq!(
        numbers_at(&resolution, &["model"]),
        vec![1, 2, 3],
        "global, then parent, then the start directory"
    );
}

/// Order follows the SLOT, not the value and not the order documents were
/// found.
///
/// The weakest slot carries the largest value here, so an implementation that
/// ordered by the value itself, or that emitted an unordered ledger, produces
/// `[3, 9]` instead of `[9, 3]`.
#[test]
fn order_is_the_slot_order_and_not_the_value_or_the_visit_order() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"model": 9}"#.to_vec())
        .with_file(&child_path(), br#"{"model": 3}"#.to_vec());

    let ledger = complete(&reader);
    assert_eq!(
        numbers_at(&grapt_config::resolve(&ledger), &["model"]),
        vec![9, 3]
    );
}

/// THE LAW OF THIS FILE. Two contributors that both author an object under one
/// key are reported as TWO contributions, and no merged object is ever
/// produced.
///
/// A config-owned recursive merge answers `["provider"]` with one object
/// carrying both `endpoint` and `token`, and answers `["provider", "endpoint"]`
/// with the weaker document's value even though the nearer document never
/// authored that path. Both are out of this crate's contract. Here each
/// contributor answers only for what it actually wrote.
#[test]
fn two_contributors_at_one_path_are_reported_separately_and_never_merged() {
    let reader = DeterministicSourceReader::new()
        .with_file(
            &global_path(),
            br#"{"provider": {"endpoint": 1, "token": 2}}"#.to_vec(),
        )
        .with_file(&child_path(), br#"{"provider": {"token": 7}}"#.to_vec());

    let ledger = complete(&reader);
    let resolution = grapt_config::resolve(&ledger);

    let provider = resolution.contributions_at(&["provider"]);
    for (contribution, expected) in provider
        .iter()
        .zip([&["endpoint", "token"][..], &["token"]])
    {
        let ConfigValue::Object(entries) = contribution.value() else {
            panic!("each provider contribution must be an object");
        };
        let keys: Vec<_> = entries
            .iter()
            .map(|(key, _)| key.value().as_str())
            .collect();
        assert_eq!(keys, expected);
    }
    assert_eq!(provider.len(), 2);
    assert_eq!(numbers_at(&resolution, &["provider", "endpoint"]), [1]);
    assert_eq!(numbers_at(&resolution, &["provider", "token"]), [2, 7]);
}

/// A contributor that does not author a path is ABSENT from the result, not
/// reported as null.
///
/// "This file says nothing here" and "this file says null here" are different
/// statements, and a fold that could not tell them apart could not implement
/// a clearing `null` even if its domain called for one.
#[test]
fn a_contributor_that_does_not_author_a_path_is_absent_rather_than_null() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"a": 1}"#.to_vec())
        .with_file(&child_path(), br#"{"b": 2}"#.to_vec());

    let ledger = complete(&reader);
    let resolution = grapt_config::resolve(&ledger);

    assert_eq!(resolution.contributions_at(&["a"]).len(), 1);
    assert_eq!(resolution.contributions_at(&["b"]).len(), 1);
    assert!(
        resolution.contributions_at(&["c"]).is_empty(),
        "a path nobody authored has no contributions at all"
    );
}

/// A lookup never descends through a non-object, and never borrows another
/// contributor's shape to do so.
///
/// The weaker document authors an object at `x`; the nearer authors a scalar.
/// `["x", "deep"]` is authored by exactly one of them.
#[test]
fn a_lookup_does_not_descend_through_a_non_object() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"x": {"deep": 4}}"#.to_vec())
        .with_file(&child_path(), br#"{"x": 5}"#.to_vec());

    let ledger = complete(&reader);
    let resolution = grapt_config::resolve(&ledger);

    assert_eq!(resolution.contributions_at(&["x"]).len(), 2);
    assert_eq!(
        numbers_at(&resolution, &["x", "deep"]),
        vec![4],
        "the contributor whose `x` is a scalar contributes nothing under it"
    );
}

/// Every contribution carries the contributor that supplied it.
///
/// Provenance is per contribution and is the slot-derived identity, so a caller
/// that folded these can say afterwards which file it obeyed.
#[test]
fn each_contribution_carries_the_contributor_that_supplied_it() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"model": 1}"#.to_vec())
        .with_file(&child_path(), br#"{"model": 3}"#.to_vec());

    let ledger = complete(&reader);
    let resolution = grapt_config::resolve(&ledger);
    let contributions = resolution.contributions_at(&["model"]);
    assert_eq!(contributions.len(), 2);

    assert_eq!(contributions[0].from().slot(), SourceSlot::Global);
    assert_eq!(
        contributions[0].from().path().as_path(),
        global_path().as_path(),
        "the weaker contribution names the global file"
    );

    assert!(
        matches!(contributions[1].from().slot(), SourceSlot::Ancestor { .. }),
        "the nearer contribution comes from an ancestor slot"
    );
    assert_eq!(
        contributions[1].from().path().as_path(),
        child_path().as_path(),
        "the nearer contribution names the start directory's file"
    );
    assert!(
        contributions[1].from().rank().value() > contributions[0].from().rank().value(),
        "ranks ascend with precedence"
    );
}

/// Every contributor's whole document is reachable, weakest first.
#[test]
fn the_contributors_are_the_whole_documents_in_ascending_precedence() {
    let reader = DeterministicSourceReader::new()
        .with_file(&global_path(), br#"{"a": 1}"#.to_vec())
        .with_file(&parent_path(), br#"{"a": 2}"#.to_vec())
        .with_file(&child_path(), br#"{"a": 3}"#.to_vec());

    let ledger = complete(&reader);
    let resolution = grapt_config::resolve(&ledger);

    assert_eq!(resolution.len(), 3);
    let ranks: Vec<usize> = resolution
        .contributors()
        .map(|contribution| contribution.from().rank().value())
        .collect();
    assert!(ranks.is_sorted(), "contributors ascend in precedence");
}

/// The empty case: no documents is a COMPLETE generation with no contributors.
///
/// Every slot was looked at and none held a file. That is an answer, not a
/// failure, and it must not be confused with a slot that could not be read.
#[test]
fn a_tree_with_no_documents_is_complete_and_has_no_contributors() {
    let reader = DeterministicSourceReader::new();

    let ledger = complete(&reader);
    let resolution = grapt_config::resolve(&ledger);

    assert!(resolution.is_empty());
    assert_eq!(resolution.len(), 0);
    assert!(resolution.contributions_at(&["anything"]).is_empty());
}

#[test]
fn request_settings_validate_shadowed_documents_and_preserve_explicit_defaults(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_config::request_policy::RequestOverrides;
    use grapt_types::request_cache::ContextCompilerMode::{Baseline, Compiler};
    use grapt_types::tool_lens::{LensId, LensSelection};
    let env = RequestOverrides::from_environment;
    let empty = env(None, None)?;
    let defaults = empty.resolve([])?;
    assert_eq!(
        (defaults.tool_lens, defaults.context_compiler),
        (LensSelection::Auto, Baseline)
    );
    let decode = |raw: &str| grapt_config::decode(raw.as_bytes(), support::bounds());
    for (lens, mode, id, compiler) in [
        (" off ", " on ", LensId::Canonical, Compiler),
        ("canonical", "compiler", LensId::Canonical, Compiler),
        ("google", "off", LensId::Google, Baseline),
        ("anthropic", "baseline", LensId::Anthropic, Baseline),
        ("muse", "compiler", LensId::Muse, Compiler),
        ("openai", "on", LensId::OpenAi, Compiler),
        ("openai-shell", "on", LensId::OpenAiShell, Compiler),
    ] {
        let doc = decode(&format!(
            r#"{{"tool_lens":"{lens}", "context_compiler":"{mode}"}}"#
        ))?;
        let document = ("grapt.jsonc", doc.value());
        let file = empty.resolve([document])?;
        assert_eq!(
            (file.tool_lens, file.context_compiler),
            (LensSelection::Pinned(id), compiler)
        );
        assert_eq!(
            env(Some(lens.as_ref()), Some(mode.as_ref()))?.resolve([])?,
            file
        );
        let explicit = env(Some("auto".as_ref()), Some("off".as_ref()))?;
        assert_eq!(explicit.resolve([document])?, defaults);
    }
    let valid = decode(r#"{"tool_lens":"auto","context_compiler":"on"}"#)?;
    for (key, variable, spelling) in [
        ("tool_lens", "GRAPT_TOOL_LENS", "openai-shell"),
        ("context_compiler", "GRAPT_CONTEXT_COMPILER", "baseline"),
    ] {
        for bad in ["null", "true", "2", r#"" ""#, r#""invalid""#] {
            let invalid = decode(&format!(r#"{{"{key}":{bad}}}"#))?;
            let error = env(Some("auto".as_ref()), Some("on".as_ref()))?
                .resolve([
                    ("first.jsonc", invalid.value()),
                    ("second.jsonc", valid.value()),
                ])
                .err()
                .ok_or("shadowed invalid setting accepted")?
                .to_string();
            assert!(
                error.contains(key)
                    && error.contains(spelling)
                    && error.contains("first.jsonc")
                    && !error.contains("second.jsonc"),
                "{error}"
            );
        }
        for bad in ["", " ", "invalid"] {
            let error = env(
                (key == "tool_lens").then_some(bad.as_ref()),
                (key == "context_compiler").then_some(bad.as_ref()),
            )
            .err()
            .ok_or("invalid environment accepted")?
            .to_string();
            assert!(
                error.contains(variable) && error.contains(spelling),
                "{error}"
            );
        }
    }
    Ok(())
}
