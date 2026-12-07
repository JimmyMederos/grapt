//! The executable owner of the R4H-A acceptance corpus.
//!
use std::cell::Cell;

use grapt_types::{
    AuthenticatedClientId, ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken,
    SeatRecipientId, Timestamp,
};

use crate::auth::{
    AuthenticatedSeatPrincipal, AuthenticationPolicyVersion, PresentedCredential,
    SeatTrustBoundary, SubjectId,
};
use crate::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
use crate::error::{ApiRefusal, Redacted};

// ---------------------------------------------------------------------------
// Injected authorities. Law H2: nothing here reads an ambient clock or an
// ambient randomness source, so replay is deterministic and the row-11
// `disallowed_methods` gate has nothing to catch.
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FixedClock(i64);

impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0)
    }
}

/// Mints a DISTINCT token per call, because R4HA-03 binds one subject to one
/// client identity and a constant double would make that indistinguishable
/// from "every subject shares one identity".
#[derive(Debug)]
struct CountingIds {
    next: Cell<u64>,
}

impl CountingIds {
    fn new() -> Self {
        Self { next: Cell::new(0) }
    }
}

impl IdAuthority for CountingIds {
    fn mint(&self) -> IdToken {
        let ordinal = self.next.get();
        self.next.set(ordinal.saturating_add(1));
        match IdToken::new(format!("cli-{ordinal}")) {
            Some(token) => token,
            // `panic!` rather than a silent fallback: a double that cannot mint
            // has broken the fixture, and a witness must not continue on a
            // value it invented. The workspace denies `unwrap`/`expect`, not
            // `panic!` with a diagnostic.
            None => panic!("the counting id authority produced an empty token"),
        }
    }
}

// ---------------------------------------------------------------------------
// Fixture builders. Each panics with a diagnostic rather than returning a
// Result: an `Err` return from a helper leaves the harness no message to
// attribute a failure to.
// ---------------------------------------------------------------------------

fn subject(raw: &str) -> SubjectId {
    match SubjectId::try_new(raw) {
        Ok(value) => value,
        Err(refusal) => panic!("fixture subject {raw:?} was refused: {refusal}"),
    }
}

fn recipient(raw: &str) -> SeatRecipientId {
    match SeatRecipientId::try_new(raw) {
        Ok(value) => value,
        Err(error) => panic!("fixture recipient {raw:?} was refused: {error:?}"),
    }
}

fn policy() -> AuthenticationPolicyVersion {
    match AuthenticationPolicyVersion::try_new("auth-policy-v1") {
        Ok(value) => value,
        Err(refusal) => panic!("fixture policy was refused: {refusal}"),
    }
}

fn max_mappings(value: usize) -> MaxPrincipalMappings {
    match MaxPrincipalMappings::try_new(value) {
        Ok(bound) => bound,
        Err(refusal) => panic!("fixture bound {value} was refused: {refusal}"),
    }
}

fn directory_of(
    entries: Vec<SeatDirectoryEntry>,
    max: usize,
    ids: &CountingIds,
) -> SeatPrincipalDirectory {
    let clock = FixedClock(1_700_000_000_000);
    let authorities = DeterministicAuthorities::new(&clock, ids);
    match SeatPrincipalDirectory::configure(entries, max_mappings(max), &authorities) {
        Ok(directory) => directory,
        Err(refusal) => panic!("fixture directory was refused: {refusal}"),
    }
}

/// One subject `alpha` owning recipient `seat-alpha`, plus a second subject
/// `beta` owning `seat-beta`, which is what the DTO-spoof rows need.
fn two_seat_boundary(ids: &CountingIds) -> SeatTrustBoundary {
    let directory = directory_of(
        vec![
            SeatDirectoryEntry::new(subject("alpha"), recipient("seat-alpha")),
            SeatDirectoryEntry::new(subject("beta"), recipient("seat-beta")),
        ],
        8,
        ids,
    );
    SeatTrustBoundary::new(policy(), directory)
}

fn principal_for(boundary: &SeatTrustBoundary, name: &str) -> AuthenticatedSeatPrincipal {
    match boundary.authenticate_fixture(subject(name)) {
        Ok(principal) => principal,
        Err(refusal) => panic!("fixture authentication for {name:?} was refused: {refusal}"),
    }
}

// ---------------------------------------------------------------------------
// Corpus scenario: sealed-mapping-mints-principal          (rows QA01, QA24, QA25)
// ---------------------------------------------------------------------------

#[test]
fn a_verified_subject_resolves_server_side_and_mints_the_sealed_principal() {
    let ids = CountingIds::new();
    let boundary = two_seat_boundary(&ids);
    let principal = principal_for(&boundary, "alpha");

    assert_eq!(
        principal.recipient(),
        &recipient("seat-alpha"),
        "the recipient must come from the server-owned directory"
    );
    assert_eq!(
        principal.receipt().subject(),
        &subject("alpha"),
        "the principal must carry a receipt for the subject that was verified"
    );
    assert_eq!(
        principal.generation(),
        boundary.directory().generation(),
        "the principal must be stamped with the generation it was minted under"
    );
    assert!(
        boundary.directory().is_current(&principal),
        "a freshly minted principal is current"
    );
}

#[test]
fn one_subject_is_issued_exactly_one_client_identity() {
    let ids = CountingIds::new();
    let boundary = two_seat_boundary(&ids);

    let first = principal_for(&boundary, "alpha");
    let second = principal_for(&boundary, "alpha");

    assert_eq!(
        first.client(),
        second.client(),
        "R4HA-03: one verified subject maps to exactly one transport client \
         identity, so re-authenticating must not issue a second one"
    );

    let other = principal_for(&boundary, "beta");
    assert_ne!(
        first.client(),
        other.client(),
        "two distinct subjects must not collapse onto one client identity"
    );
}

#[test]
fn two_subjects_may_map_to_one_recipient() {
    let ids = CountingIds::new();
    let directory = directory_of(
        vec![
            SeatDirectoryEntry::new(subject("alpha"), recipient("shared-seat")),
            SeatDirectoryEntry::new(subject("beta"), recipient("shared-seat")),
        ],
        8,
        &ids,
    );
    let boundary = SeatTrustBoundary::new(policy(), directory);

    let first = principal_for(&boundary, "alpha");
    let second = principal_for(&boundary, "beta");

    assert_eq!(
        first.recipient(),
        second.recipient(),
        "R4HA-03 permits multiple distinct verified subjects to map to the \
         same recipient"
    );
    assert_ne!(
        first.client(),
        second.client(),
        "sharing a recipient must not merge two subjects' client identities"
    );
}

// ---------------------------------------------------------------------------
// Corpus scenario: inert-client-id-is-refused                          (row QA05)
// ---------------------------------------------------------------------------

#[test]
fn a_caller_authored_client_identity_is_refused_for_provenance() {
    use grapt_types::AuthenticatedClientId;

    let ids = CountingIds::new();
    let boundary = two_seat_boundary(&ids);

    // `AuthenticatedClientId::new` is PUBLIC, so this is a syntactically
    // perfect identity. It is refused because of where it came from, not
    // because of how it looks.
    let Some(authored) = AuthenticatedClientId::new("cli-0") else {
        panic!("the fixture client identity must be constructible");
    };
    let presented = PresentedCredential::claiming("any-material", authored);

    let refusal = match boundary.authenticate(&presented) {
        Ok(_) => panic!("a caller-authored client identity must never authenticate"),
        Err(refusal) => refusal,
    };
    assert!(
        matches!(refusal, ApiRefusal::ClientIdentityNotIssuedHere { .. }),
        "provenance is its own refusal, ahead of and distinct from the generic \
         credential refusal; got {refusal:?}"
    );

    // And `cli-0` is exactly what the directory issued to `alpha`, so the
    // refusal is not an accident of the value being unknown.
    let principal = principal_for(&boundary, "alpha");
    assert_eq!(
        principal.client().as_str(),
        "cli-0",
        "the authored value matches a REAL issued identity, which is what makes \
         this a provenance test rather than a validity test"
    );
}

// ---------------------------------------------------------------------------
// Corpus scenario: revocation-invalidates-live-principal         (rows QA08, QA09)
// ---------------------------------------------------------------------------

#[test]
fn a_principal_minted_under_a_superseded_generation_is_not_current() {
    let ids = CountingIds::new();
    let mut boundary = two_seat_boundary(&ids);

    // Minted under generation 1, while the mapping is live.
    let principal = principal_for(&boundary, "alpha");
    assert!(boundary.directory().is_current(&principal));

    // Revoke a DIFFERENT subject. The principal for `alpha` is still mapped,
    // and it still becomes inert, because the generation is directory-wide.
    if let Err(refusal) = boundary.revoke(&subject("beta")) {
        panic!("revoking a live mapping must succeed: {refusal}");
    }

    assert!(
        !boundary.directory().is_current(&principal),
        "a principal minted under a superseded generation is not current"
    );
}

#[test]
fn revoking_a_mapping_advances_the_directory_generation() {
    let ids = CountingIds::new();
    let mut boundary = two_seat_boundary(&ids);
    let before = boundary.directory().generation();

    if let Err(refusal) = boundary.revoke(&subject("beta")) {
        panic!("revoking a live mapping must succeed: {refusal}");
    }
    let after = boundary.directory().generation();

    assert_eq!(
        after.value(),
        before.value() + 1,
        "revocation must advance the generation, or nothing already minted \
         notices the withdrawal"
    );

    // The revoked subject can no longer authenticate at all.
    match boundary.authenticate_fixture(subject("beta")) {
        Ok(_) => panic!("a revoked subject must not resolve"),
        Err(refusal) => assert!(matches!(refusal, ApiRefusal::CredentialRejected { .. })),
    }
}

// ---------------------------------------------------------------------------
// Corpus scenario: directory-bound-refuses-oversize              (rows QA10, QA11)
// ---------------------------------------------------------------------------

#[test]
fn an_oversized_directory_configuration_is_refused_whole() {
    let ids = CountingIds::new();
    let clock = FixedClock(1);
    let authorities = DeterministicAuthorities::new(&clock, &ids);

    let entries = vec![
        SeatDirectoryEntry::new(subject("alpha"), recipient("seat-alpha")),
        SeatDirectoryEntry::new(subject("beta"), recipient("seat-beta")),
        SeatDirectoryEntry::new(subject("gamma"), recipient("seat-gamma")),
    ];
    let outcome = SeatPrincipalDirectory::configure(entries, max_mappings(2), &authorities);

    match outcome {
        Ok(directory) => panic!(
            "an oversized configuration must be refused, but a directory of {} \
             was built",
            directory.len()
        ),
        Err(refusal) => assert!(
            matches!(refusal, ApiRefusal::DirectoryBoundExceeded { max: 2 }),
            "the refusal names the BOUND and not the observed count; got {refusal:?}"
        ),
    }
}

#[test]
fn a_duplicate_verified_subject_is_refused_at_configuration() {
    let ids = CountingIds::new();
    let clock = FixedClock(1);
    let authorities = DeterministicAuthorities::new(&clock, &ids);

    let entries = vec![
        SeatDirectoryEntry::new(subject("alpha"), recipient("seat-alpha")),
        SeatDirectoryEntry::new(subject("alpha"), recipient("seat-beta")),
    ];
    let outcome = SeatPrincipalDirectory::configure(entries, max_mappings(8), &authorities);

    match outcome {
        Ok(_) => panic!(
            "R4HA-03: one subject may never map to multiple recipients, so a \
             duplicate is a refusal rather than a last-one-wins overwrite"
        ),
        Err(refusal) => assert!(matches!(refusal, ApiRefusal::DuplicateSubject { .. })),
    }
}

// ---------------------------------------------------------------------------
// Corpus scenario: errors-do-not-echo                                  (row QA23)
// ---------------------------------------------------------------------------

#[test]
fn a_refusal_never_renders_what_it_observed() {
    let secret = "secret-observation";
    let cases = [
        ApiRefusal::CredentialRejected {
            observed: Redacted::new(secret.to_owned()),
        },
        ApiRefusal::ClientIdentityNotIssuedHere {
            observed: Redacted::new(secret.to_owned()),
        },
        ApiRefusal::DuplicateSubject {
            observed: Redacted::new(secret.to_owned()),
        },
        ApiRefusal::SubjectMalformed {
            max: 12,
            observed: Redacted::new(secret.to_owned()),
        },
    ];

    for refusal in &cases {
        assert!(!refusal.to_string().contains(secret));
        assert!(!format!("{refusal:?}").contains(secret));
    }
    assert!(cases[3].to_string().contains("12"));
}

#[test]
fn a_presented_credential_never_renders_its_material() {
    let credential = "SECRET-MATERIAL-hunter2";
    let claimed_client = "CLAIMED-CLIENT-secret-shaped";
    let Some(claimed) = AuthenticatedClientId::new(claimed_client) else {
        panic!("the secret-render fixture client id must be valid");
    };
    let presented = PresentedCredential::claiming(credential, claimed);

    let rendering = format!("{presented:?}");
    assert!(
        !rendering.contains(credential),
        "the raw credential holder must redact its material: {rendering}"
    );
    assert!(
        !rendering.contains(claimed_client),
        "the raw credential holder must not print caller-authored identity text: {rendering}"
    );
    assert!(
        rendering.contains("<redacted>"),
        "the redaction must be visible rather than silently omitting the fields: {rendering}"
    );
}

// ---------------------------------------------------------------------------
// Two directories at the same generation may recognise the same principal.
// ---------------------------------------------------------------------------

#[test]
fn a_principal_remains_current_only_at_its_directory_generation() {
    let first_ids = CountingIds::new();
    let mut first = two_seat_boundary(&first_ids);
    let principal = principal_for(&first, "alpha");

    // A second, independently configured directory holding the SAME mapping.
    let second_ids = CountingIds::new();
    let second = two_seat_boundary(&second_ids);

    assert!(
        second.directory().is_current(&principal),
        "two directories at the same generation agree, which is what makes the \
         next assertion meaningful rather than incidental"
    );

    if let Err(refusal) = first.revoke(&subject("beta")) {
        panic!("revoking a live mapping must succeed: {refusal}");
    }
    assert!(
        !first.directory().is_current(&principal),
        "the directory that advanced no longer recognises the principal"
    );
}
