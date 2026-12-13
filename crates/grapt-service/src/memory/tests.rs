use std::fs;
use std::sync::{Arc, Barrier};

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

    store_a.write(&topic, "Updated architecture note.\n")?;
    let updated = store_a.read(&topic)?.ok_or("expected updated arch")?;
    assert_eq!(updated.content, "Updated architecture note.\n");

    assert!(store_b.list()?.is_empty());
    assert!(store_b.read(&index)?.is_none());
    assert!(store_b.search("Updated")?.hits.is_empty());

    assert!(store_a.delete(&topic)?);
    assert!(!store_a.delete(&topic)?);
    assert_eq!(store_a.clear_all()?, 1);
    assert!(store_a.list()?.is_empty());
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

    let too_big = "x".repeat(MAX_FILE_BYTES + 1);
    assert!(matches!(
        store.write(&index, &too_big),
        Err(MemoryError::FileTooLarge { .. })
    ));

    let lines_201 = "line\n".repeat(MAX_INDEX_LINES + 1);
    assert!(matches!(
        store.write(&index, &lines_201),
        Err(MemoryError::IndexTooManyLines { .. })
    ));
    let lines_200 = "line\n".repeat(MAX_INDEX_LINES);
    store.write(&index, &lines_200)?;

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
    store_many.write(&index, "index ok\n")?;
    store_many.write(&MemoryName::parse("topic-00")?, "replaced\n")?;
    Ok(())
}

#[test]
fn concurrent_writers_never_exceed_topic_or_byte_quotas() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let service = tmp.path().join("service");
    let ws_topics = tmp.path().join("ws-topics");
    let ws_bytes = tmp.path().join("ws-bytes");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws_topics)?;
    fs::create_dir_all(&ws_bytes)?;

    // Pre-fill 60 topics, then race 16 threads to create 16 more topics.
    let store_topics = MemoryStore::open(&service, &ws_topics)?;
    for i in 0..60 {
        store_topics.write(&MemoryName::parse(&format!("pre-{i:02}"))?, "seed\n")?;
    }
    let barrier = Arc::new(Barrier::new(16));
    let mut handles = Vec::new();
    for i in 0..16 {
        let store = store_topics.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            if let Ok(name) = MemoryName::parse(&format!("race-{i:02}")) {
                let _ = store.write(&name, "concurrent\n");
            }
        }));
    }
    for handle in handles {
        handle
            .join()
            .map_err(|_| "concurrent topic thread panicked")?;
    }
    let final_topics = store_topics.list()?;
    assert_eq!(final_topics.len(), MAX_TOPIC_FILES);

    // Pre-fill 14 * 16 KiB = 224 KiB, then race 8 threads writing 16 KiB each.
    let store_bytes = MemoryStore::open(&service, &ws_bytes)?;
    let payload = "b".repeat(MAX_FILE_BYTES);
    for i in 0..14 {
        store_bytes.write(&MemoryName::parse(&format!("fill-{i:02}"))?, &payload)?;
    }
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let store = store_bytes.clone();
        let barrier = Arc::clone(&barrier);
        let body = payload.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            if let Ok(name) = MemoryName::parse(&format!("byte-{i:02}")) {
                let _ = store.write(&name, &body);
            }
        }));
    }
    for handle in handles {
        handle
            .join()
            .map_err(|_| "concurrent byte thread panicked")?;
    }
    let final_entries = store_bytes.list()?;
    let total_bytes: usize = final_entries.iter().map(|entry| entry.bytes).sum();
    assert!(
        total_bytes <= MAX_WORKSPACE_BYTES,
        "concurrent writers exceeded workspace byte quota: {total_bytes}"
    );
    assert_eq!(total_bytes, MAX_WORKSPACE_BYTES);
    Ok(())
}

#[test]
fn stale_temp_files_are_swept_and_never_brick_list_write_or_clear() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let service = tmp.path().join("service");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws)?;

    let store = MemoryStore::open(&service, &ws)?;
    let note = MemoryName::parse("arch")?;
    store.write(&note, "legitimate note\n")?;

    let bucket = service.join("memory").join(store.bucket_id());
    for i in 0..160 {
        fs::write(bucket.join(format!(".tmp-99999-{i}")), "orphaned")?;
    }

    // list() ignores stale .tmp-* files and does not fail DirectoryScanLimit.
    let listed = store.list()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "arch");

    // write() sweeps stale .tmp-* files and succeeds.
    store.write(&MemoryName::parse("next")?, "fresh\n")?;
    let remaining_tmp = fs::read_dir(&bucket)?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".tmp-"))
        })
        .count();
    assert_eq!(remaining_tmp, 0);

    // clear_all() also sweeps stale .tmp-* files cleanly.
    for i in 0..140 {
        fs::write(bucket.join(format!(".tmp-88888-{i}")), "orphaned")?;
    }
    assert_eq!(store.clear_all()?, 2);
    assert!(store.list()?.is_empty());
    Ok(())
}

#[test]
fn git_subdirectories_share_repo_bucket_and_worktrees_stay_distinct() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let subdir = repo.join("crates").join("sub");
    let worktree = tmp.path().join("repo-wt");
    let wt_subdir = worktree.join("src");
    fs::create_dir_all(repo.join(".git"))?;
    fs::create_dir_all(&subdir)?;
    fs::create_dir_all(&wt_subdir)?;
    fs::write(worktree.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n")?;

    assert_eq!(workspace_bucket_id(&repo)?, workspace_bucket_id(&subdir)?);
    assert_eq!(
        workspace_bucket_id(&worktree)?,
        workspace_bucket_id(&wt_subdir)?
    );
    assert_ne!(workspace_bucket_id(&repo)?, workspace_bucket_id(&worktree)?);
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
    let result = store.search("MATCH-TOKEN")?;
    assert!(result.truncated);
    assert!(result.hits.len() <= MAX_SEARCH_HITS);
    let encoded = serde_json::to_vec(&result)?;
    assert!(encoded.len() <= MAX_SEARCH_OUTPUT_BYTES);
    assert!(store.search("   ").is_err());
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

    let bucket = service.join("memory").join(store.bucket_id());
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

#[test]
fn a_bucket_locked_by_another_process_refuses_instead_of_hanging() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let service = tmp.path().join("service");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws)?;
    let store = MemoryStore::open(&service, &ws)?;
    let index = MemoryName::parse("MEMORY")?;
    store.write(&index, "first\n")?;

    // Another process's lock: a separate open file description holds it.
    let lock = service
        .join("memory")
        .join(store.bucket_id())
        .join(".memory.lock");
    let holder = fs::OpenOptions::new().read(true).write(true).open(&lock)?;
    holder.lock()?;
    let (sent, outcome) = std::sync::mpsc::channel();
    let (worker_service, worker_ws) = (service.clone(), ws.clone());
    std::thread::spawn(move || {
        let attempt = MemoryStore::open(&worker_service, &worker_ws)
            .and_then(|store| store.write(&MemoryName::parse("MEMORY")?, "second\n"));
        let _ = sent.send(attempt);
    });
    let refused = outcome.recv_timeout(std::time::Duration::from_secs(30))?;
    assert!(
        matches!(refused, Err(MemoryError::LockBusy { .. })),
        "{refused:?}"
    );
    assert_eq!(
        store.read(&index)?.map(|file| file.content).as_deref(),
        Some("first\n")
    );

    holder.unlock()?;
    store.write(&index, "second\n")?;
    assert_eq!(
        store.read(&index)?.map(|file| file.content).as_deref(),
        Some("second\n")
    );
    Ok(())
}
