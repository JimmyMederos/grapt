//! SQLite's in-memory database name never touches the filesystem. Its own
//! test binary, because it changes the process's working directory.
#[path = "../../../test-support/tmp_guard.rs"]
mod tmp_guard;
use grapt_store::EventStore;
use tmp_guard::Dir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn an_in_memory_name_creates_no_file() -> TestResult {
    let scratch = Dir::new("open-memory")?;
    let previous = std::env::current_dir()?;
    std::env::set_current_dir(&scratch)?;
    let opened = (|| -> TestResult {
        let store = EventStore::open(std::path::Path::new(":memory:"), "open-memory-fixture")?;
        assert!(
            store.read_pool()?.is_none(),
            "a memory store has independent readers"
        );
        Ok(())
    })();
    let left: Vec<_> = std::fs::read_dir(&scratch)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    std::env::set_current_dir(previous)?;
    opened?;
    assert!(left.is_empty(), "files written: {left:?}");
    Ok(())
}
