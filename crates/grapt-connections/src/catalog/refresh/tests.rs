use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FETCHED: &str = r#"{"openrouter":{"id":"openrouter","models":{
    "new/model":{"id":"new/model","limit":{"context":9}},
    "kept/model":{"id":"kept/model","limit":{"context":2}}}},
  "unconnected":{"id":"unconnected","models":{"x":{"id":"x"}}}}"#;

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
    std::fs::write(root.join(CACHE_FILE), b"{}")?;
    assert!(Cached::read(&root).is_err());
    std::fs::remove_dir_all(&root)?;
    Ok(())
}
