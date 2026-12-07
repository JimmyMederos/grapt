//! Compile-fail probes for the private approval state and resolved capability identity.

#[test]
fn session_grant_is_unreachable_outside_the_policy_boundary() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/probes/*.rs");
}
