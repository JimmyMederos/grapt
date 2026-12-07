use grapt_session::subagent::service as subagent_service;
use grapt_store::EventStore;

#[test]
fn listing_does_not_create_schema() -> Result<(), Box<dyn std::error::Error>> {
    let store = EventStore::open_in_memory()?;
    let parent = "ses_parent".parse()?;
    assert!(subagent_service::list_children_on(&store, &parent, None)?
        .children
        .is_empty());
    let count: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name = 'subagent_operation'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(count, 0);
    Ok(())
}
