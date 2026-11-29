//! SQLite's in-memory database name never touches the filesystem. Its own
//! test binary, because it changes the process's working directory.
use grapt_store::{EventStore, OsRandomIds};
use grapt_types::IdAuthority;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn an_in_memory_name_creates_no_file() -> TestResult {
    let ids = OsRandomIds::seed()?;
    let scratch = std::env::temp_dir().join(format!("open-memory-{}", ids.mint().as_str()));
    std::fs::create_dir(&scratch)?;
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
    let _removed = std::fs::remove_dir_all(&scratch);
    opened?;
    assert!(left.is_empty(), "files written: {left:?}");
    Ok(())
}
