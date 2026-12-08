//! The compressed image form restores the reviewed catalog byte for byte.
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn bundled_catalog_restores_the_reviewed_json_exactly_from_a_smaller_image_form() -> TestResult {
    let reviewed: &[u8] = include_bytes!("models.dev-2026-11-03.json");
    assert_eq!(bundled()?, reviewed);
    assert!(
        BUNDLED_GZIP.len() * 4 < reviewed.len(),
        "{} compressed bytes for {} catalog bytes",
        BUNDLED_GZIP.len(),
        reviewed.len()
    );
    Ok(())
}
