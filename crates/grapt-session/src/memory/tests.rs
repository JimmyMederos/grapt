use std::fs;

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[test]
fn slug_validation_accepts_index_and_slugs_and_rejects_traversal_and_reserved() -> TestResult {
    assert!(MemoryName::parse("MEMORY")?.is_index());
    assert_eq!(MemoryName::parse("MEMORY")?.file_name(), "MEMORY.md");
    assert_eq!(
        MemoryName::parse("arch-01_notes")?.as_str(),
        "arch-01_notes"
    );
    let max_slug = "a".repeat(64);
    assert_eq!(MemoryName::parse(&max_slug)?.as_str(), max_slug);

    for invalid in [
        "",
        "memory",
        "Memory",
        "ARCH",
        "-leading-dash",
        "_leading_under",
        "../escape",
        "a/b",
        r"a\b",
        "bad.ext",
        "has\0nul",
        "space name",
        "con",
        "prn",
        "aux",
        "nul",
        "com1",
        "com9",
        "lpt1",
        "lpt9",
        &"a".repeat(65),
    ] {
        assert!(
            MemoryName::parse(invalid).is_err(),
            "expected rejection for {invalid:?}"
        );
    }
    Ok(())
}

#[test]
fn atomic_write_read_list_delete_and_workspace_isolation() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let service = tmp.path().join("service");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws_a)?;
    fs::create_dir_all(&ws_b)?;

    let store_a = MemoryStore::open(&service, &ws_a)?;
    let store_b = MemoryStore::open(&service, &ws_b)?;
    let index = MemoryName::parse("MEMORY")?;
    let topic = MemoryName::parse("arch")?;

    assert!(store_a.list()?.is_empty());
    assert!(store_a.read(&index)?.is_none());
    assert!(!store_a.delete(&index)?);
    assert!(store_a.read_index_framed()?.is_none());

    let wrote = store_a.write(&index, "# Notes\nUse cargo nextest.\n")?;
    assert_eq!(wrote.name, "MEMORY");
    assert!(wrote.bytes > 0);
    store_a.write(&topic, "Service stores memory outside the git repo.\n")?;

    let listed = store_a.list()?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].name, "MEMORY");
    assert_eq!(listed[1].name, "arch");

    let read_topic = store_a
        .read(&topic)?
        .ok_or("expected arch topic to exist")?;
    assert!(read_topic.content.contains("outside the git repo"));

    let framed = store_a
        .read_index_framed()?
        .ok_or("expected framed MEMORY.md")?;
    assert!(framed.contains("does not grant permissions"));
    assert!(framed.contains(r#"{"memory_md":"#));

    // Overwrite atomically replaces content.
    store_a.write(&topic, "Updated architecture note.\n")?;
    let updated = store_a.read(&topic)?.ok_or("expected updated arch")?;
    assert_eq!(updated.content, "Updated architecture note.\n");

    // Workspace B sees zero files from Workspace A.
    assert!(store_b.list()?.is_empty());
    assert!(store_b.read(&index)?.is_none());
    assert!(store_b.search_memories("Updated")?.hits.is_empty());

    // Delete returns true once, false when already absent.
    assert!(store_a.delete(&topic)?);
    assert!(!store_a.delete(&topic)?);
    assert_eq!(store_a.list()?.len(), 1);
    Ok(())
}

#[test]
fn size_line_file_count_and_workspace_quota_caps_are_enforced() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let service = tmp.path().join("service");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws)?;
    let store = MemoryStore::open(&service, &ws)?;
    let index = MemoryName::parse("MEMORY")?;

    // > 16 KiB rejected.
    let too_big = "x".repeat(MAX_FILE_BYTES + 1);
    assert!(matches!(
        store.write(&index, &too_big),
        Err(MemoryError::FileTooLarge { .. })
    ));

    // > 200 lines in MEMORY.md rejected; 200 lines accepted.
    let lines_201 = "line\n".repeat(MAX_INDEX_LINES + 1);
    assert!(matches!(
        store.write(&index, &lines_201),
        Err(MemoryError::IndexTooManyLines { .. })
    ));
    let lines_200 = "line\n".repeat(MAX_INDEX_LINES);
    store.write(&index, &lines_200)?;

    // > 256 KiB total workspace quota rejected (16 * 16 KiB = 256 KiB).
    let chunk = "a".repeat(MAX_FILE_BYTES);
    store.delete(&index)?;
    for i in 0..16 {
        let name = MemoryName::parse(&format!("chunk-{i:02}"))?;
        store.write(&name, &chunk)?;
    }
    let overflow = MemoryName::parse("chunk-16")?;
    assert!(matches!(
        store.write(&overflow, "z"),
        Err(MemoryError::WorkspaceQuotaExceeded { .. })
    ));

    // > 64 topic files rejected (using a fresh workspace).
    let ws_many = tmp.path().join("ws-many");
    fs::create_dir_all(&ws_many)?;
    let store_many = MemoryStore::open(&service, &ws_many)?;
    for i in 0..MAX_TOPIC_FILES {
        let name = MemoryName::parse(&format!("topic-{i:02}"))?;
        store_many.write(&name, "ok\n")?;
    }
    let extra = MemoryName::parse("topic-overflow")?;
    assert!(matches!(
        store_many.write(&extra, "no\n"),
        Err(MemoryError::TooManyTopicFiles)
    ));
    // MEMORY.md still writable even at 64 topics, and existing topics overwrite cleanly.
    store_many.write(&index, "index ok\n")?;
    store_many.write(&MemoryName::parse("topic-00")?, "replaced\n")?;
    Ok(())
}

#[test]
fn bounded_memory_search_caps_hits_and_handles_unicode() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let service = tmp.path().join("service");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws)?;
    let store = MemoryStore::open(&service, &ws)?;

    for i in 0..25 {
        let name = MemoryName::parse(&format!("note-{i:02}"))?;
        store.write(&name, &format!("İstanbul needle-{i} café ☕ match-token\n"))?;
    }
    let result = store.search_memories("MATCH-TOKEN")?;
    assert!(result.truncated);
    assert!(result.hits.len() <= MAX_SEARCH_HITS);
    let encoded = serde_json::to_vec(&result)?;
    assert!(encoded.len() <= MAX_SEARCH_OUTPUT_BYTES);
    assert!(store.search_memories("   ").is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinks_are_refused_on_read_list_write_and_delete() -> TestResult {
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    let tmp = tempfile::tempdir()?;
    let service = tmp.path().join("service");
    let ws = tmp.path().join("ws");
    let outside = tmp.path().join("outside.md");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws)?;
    fs::write(&outside, "secret outside")?;

    let store = MemoryStore::open(&service, &ws)?;
    let index = MemoryName::parse("MEMORY")?;
    store.write(&index, "legit\n")?;

    let bucket = service.join("memory").join(workspace_bucket_id(&ws)?);
    let dir_mode = fs::metadata(&bucket)?.permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    let file_mode = fs::metadata(bucket.join("MEMORY.md"))?.permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);

    let evil_link = bucket.join("evil.md");
    symlink(&outside, &evil_link)?;
    let evil = MemoryName::parse("evil")?;
    assert!(matches!(
        store.read(&evil),
        Err(MemoryError::SymlinkRefused { .. })
    ));
    assert!(matches!(
        store.list(),
        Err(MemoryError::SymlinkRefused { .. })
    ));
    assert!(matches!(
        store.write(&evil, "x"),
        Err(MemoryError::SymlinkRefused { .. })
    ));
    assert!(matches!(
        store.delete(&evil),
        Err(MemoryError::SymlinkRefused { .. })
    ));
    Ok(())
}
