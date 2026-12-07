//! Compile-fail probes for the inbox's type-level laws.
#[test]
fn the_inbox_type_level_laws_reject_their_counterexamples() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/inbox/probes/*.rs");
}
