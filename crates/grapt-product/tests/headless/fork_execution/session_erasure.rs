//! Deleting a Session erases it: none of its text survives in any file the
//! product keeps, and what its forks and neighbours need still does.
use super::*;

pub(crate) fn files_under(root: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("list {}: {error}", directory.display()))
        {
            let path = entry
                .unwrap_or_else(|error| panic!("entry: {error}"))
                .path();
            if path.is_dir() && !path.is_symlink() {
                pending.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

/// Every file under `root` whose bytes hold `text`: the database, its WAL and
/// shared memory, artifacts and logs alike.
pub(crate) fn files_holding(root: &Path, text: &str) -> Vec<std::path::PathBuf> {
    let holds = |path: &std::path::PathBuf| {
        fs::read(path).is_ok_and(|bytes| {
            let mut runs = bytes.windows(text.len());
            runs.any(|run| run == text.as_bytes())
        })
    };
    files_under(root).into_iter().filter(holds).collect()
}

fn assert_erased(root: &Path, texts: &[&str]) {
    for text in texts {
        let held = files_holding(root, text);
        assert!(
            held.is_empty(),
            "deleted text {text:?} survives in {held:?}"
        );
    }
}

pub(crate) fn delete(address: SocketAddr, session: &str) {
    let path = format!("/api/session/{session}");
    let answer = request(address, "DELETE", &path, "");
    assert_eq!(answer.0, 204, "delete refused: {answer:?}");
    assert_eq!(request(address, "GET", &path, "").0, 404);
}

#[test]
fn a_deleted_session_leaves_no_text_on_disk_and_its_forks_and_neighbours_whole() {
    let _journey = process_journey_custody();
    let root = root("session-erasure");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 180_000);
    let provider = ProviderFixture::start(vec![
        Script::SuccessText("ZQ-early-answer"),
        Script::SuccessText("ZQ-later-answer"),
        Script::SuccessText("ZQ-shared-answer"),
        Script::SuccessText("ZQ-shared-answer"),
        Script::SuccessText("ZQ-fork-answer"),
    ]);
    let mut product = spawn(&root, provider.address);
    let address = await_ready(&root, &mut product);

    let parent = create(address);
    prompt_succeeded(&root, address, &parent, "msg_early", "ZQ-early-task");
    let forked = fork(address, &parent);
    prompt_succeeded(&root, address, &parent, "msg_later", "ZQ-later-task");
    prompt_succeeded(&root, address, &parent, "msg_shared", "ZQ-parent-task");
    let neighbour = create(address);
    prompt_succeeded(
        &root,
        address,
        &neighbour,
        "msg_neighbour",
        "neighbour task",
    );
    let neighbours = turns(address, &neighbour);
    let early = [("user", "ZQ-early-task"), ("assistant", "ZQ-early-answer")];
    for text in ["ZQ-later-task", "ZQ-later-answer"] {
        assert!(
            !files_holding(&root, text).is_empty(),
            "{text} was never stored"
        );
    }

    delete(address, &parent);
    let parents_own = ["ZQ-later-task", "ZQ-later-answer", "ZQ-parent-task"];
    assert_erased(&root, &parents_own);
    assert_eq!(texts(&turns(address, &forked)), early);
    assert_eq!(turns(address, &neighbour), neighbours);

    // The fork still reads its inherited state after its parent is gone, and
    // after a restart folds the store again.
    product.stop_after_witness(&root);
    drop(product);
    assert_erased(&root, &parents_own);
    // A new process spares files too fresh to know who captured them; make
    // these old, as after a later restart.
    for path in files_under(&root.join("dogfood-artifacts")) {
        fs::File::options()
            .append(true)
            .open(&path)
            .and_then(|file| file.set_modified(std::time::UNIX_EPOCH))
            .unwrap_or_else(|error| panic!("age {}: {error}", path.display()));
    }
    let mut product = spawn(&root, provider.address);
    let address = await_ready(&root, &mut product);
    prompt_succeeded(&root, address, &forked, "msg_fork", "ZQ-fork-task");
    let request = |call| -> serde_json::Value {
        serde_json::from_str(&request_body(&provider, call))
            .unwrap_or_else(|error| panic!("request JSON: {error}"))
    };
    let (first, continued) = (request(0), request(4));
    assert_eq!(continued["prompt_cache_key"], first["prompt_cache_key"]);
    assert!(continued.to_string().contains("ZQ-early-answer"));

    delete(address, &forked);
    let everything = ["ZQ-early", "ZQ-later", "ZQ-parent", "ZQ-fork"];
    assert_erased(&root, &everything);
    assert_eq!(turns(address, &neighbour), neighbours);
    product.stop_after_witness(&root);
    assert_erased(&root, &everything);
}

/// A running turn is stopped first, so nothing it still held is written back.
#[test]
fn deleting_a_running_session_leaves_none_of_its_text() {
    let _journey = process_journey_custody();
    let root = root("session-erasure-running");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 180_000);
    let provider = ProviderFixture::start(vec![Script::StallBeforeFirstFragment]);
    let mut product = spawn(&root, provider.address);
    let address = await_ready(&root, &mut product);
    let session = create(address);
    for (id, text) in [("msg_running", "ZQ-running"), ("msg_queued", "ZQ-queued")] {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            &serde_json::json!({"id":id,"text":text,"delivery":"queue","resume":true}).to_string(),
        );
    }
    wait_calls(&provider.calls, 1);
    delete(address, &session);
    assert_erased(&root, &["ZQ-running", "ZQ-queued"]);
    product.stop_after_witness(&root);
    assert_erased(&root, &["ZQ-running", "ZQ-queued"]);
}
