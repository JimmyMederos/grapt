use super::*;
use serde_json::json;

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
fn only_absent_models_of_connected_described_providers_are_added() -> TestResult {
    let cached = Cached::fetched(FETCHED.as_bytes(), Some("\"v1\""), 5)?;
    let mut public = json!({
        "openrouter":{"id":"openrouter","models":{"kept/model":{"id":"kept/model","limit":{"context":1}}}},
        "unconnected":{"id":"unconnected","models":{}}
    });
    cached.merge_into(&mut public, ["openrouter", "absent"]);
    assert_eq!(
        public["openrouter"]["models"]["kept/model"]["limit"]["context"],
        1
    );
    assert_eq!(
        public["openrouter"]["models"]["new/model"]["limit"]["context"],
        9
    );
    assert!(public["unconnected"]["models"]["x"].is_null());
    assert!(public.get("absent").is_none());
    Ok(())
}

#[test]
fn the_cache_round_trips_through_the_profile() -> TestResult {
    let root = std::env::temp_dir().join(format!("grapt-catalog-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root)?;
    assert_eq!(Cached::read(&root)?, None);
    let cached = Cached::fetched(FETCHED.as_bytes(), Some("\"v1\""), 5)?;
    cached.write(&root)?;
    let read = Cached::read(&root)?.ok_or("cache absent after write")?;
    assert_eq!(read, cached);
    assert_eq!((read.etag(), read.fetched_ms()), (Some("\"v1\""), 5));
    std::fs::write(root.join(CACHE_FILE), b"{}")?;
    assert!(Cached::read(&root).is_err());
    std::fs::remove_dir_all(&root)?;
    Ok(())
}
