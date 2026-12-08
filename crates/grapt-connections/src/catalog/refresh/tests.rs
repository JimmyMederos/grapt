use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FETCHED: &str = r#"{"openrouter":{"id":"openrouter","models":{
    "new/model":{"id":"new/model","limit":{"context":9}},
    "kept/model":{"id":"kept/model","limit":{"context":2}}}},
  "unconnected":{"id":"unconnected","models":{"x":{"id":"x"}}}}"#;

#[test]
fn a_damaged_fetched_catalog_keeps_its_parse_cause() {
    assert!(
        matches!(
            Cached::fetched(b"not json", None, 0),
            Err(crate::catalog::CatalogError::Parse(message, Some(_)))
                if message == "fetched model catalog does not have the catalog's shape"
        ),
        "damaged bytes must refuse as a parse failure keeping serde's cause"
    );
}

#[test]
fn malformed_or_misidentified_catalogs_are_refused() {
    for body in [
        "[]",
        "{}",
        "not json",
        r#"{"a":{"id":"b","models":{}}}"#,
        r#"{"a":{"id":"a"}}"#,
        r#"{"a":{"id":"a","models":{"m":{"id":"n"}}}}"#,
    ] {
        assert!(Cached::fetched(body.as_bytes(), None, 0).is_err(), "{body}");
    }
}

#[test]
fn the_cache_round_trips_through_the_profile() -> TestResult {
    let root = std::env::temp_dir().join(format!("grapt-catalog-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root)?;
    assert_eq!(Cached::read(&root)?, None);
    let cached = Cached::fetched(FETCHED.as_bytes(), Some("\"v1\""), 5)?;
    let abandoned_stage = root.join(format!(".{CACHE_FILE}.new"));
    std::fs::write(&abandoned_stage, b"incomplete cache")?;
    cached.write(&root)?;
    assert_eq!(std::fs::read(&abandoned_stage)?, b"incomplete cache");
    let read = Cached::read(&root)?.ok_or("cache absent after write")?;
    assert_eq!(read, cached);
    assert_eq!((read.etag(), read.fetched_ms()), (Some("\"v1\""), 5));
    assert!(read
        .models("openrouter")
        .is_some_and(|models| models.len() == 2));
    grapt_login::profile_security::replace_private_snapshot(&root, CACHE_FILE, b"{}")?;
    assert!(
        matches!(
            Cached::read(&root),
            Err(crate::catalog::CatalogError::Parse(_, Some(_)))
        ),
        "a cache that is not a catalog cache must keep serde's cause"
    );
    std::fs::remove_dir_all(&root)?;
    Ok(())
}
