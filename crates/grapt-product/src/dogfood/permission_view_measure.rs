use super::*;

#[test]
fn reader_limit_falls_back_without_retaining_another_generation(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut store = grapt_store::EventStore::open_in_memory()?;
    grapt_permission::PermissionHttpState::initialize(&mut store)?;
    let view = PermissionView::default();
    *view.published.lock().map_err(|_| "view lock poisoned")? =
        build(store.connection())?.map(Arc::new);
    let client = grapt_types::AuthenticatedClientId::new("client_view").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "subject",
        client: &client,
    };
    view.readers.store(MAX_READERS, Ordering::Release);
    assert!(view.poll(&owner, None).is_none());
    assert_eq!(
        view.readers.load(Ordering::Acquire),
        MAX_READERS,
        "overload leaked a lease"
    );
    view.readers.store(0, Ordering::Release);
    let page = view
        .poll(&owner, None)
        .ok_or("available snapshot not used")?
        .map_err(|error| format!("{error:?}"))?;
    assert!(page.requests.is_empty());
    assert_eq!(
        view.readers.load(Ordering::Acquire),
        0,
        "completed poll retained a lease"
    );
    let absent: SessionId = "ses_absent".parse()?;
    assert!(matches!(
        view.poll(&owner, Some(&absent)),
        Some(Err(PollError::MissingSession(_)))
    ));
    assert_eq!(
        view.readers.load(Ordering::Acquire),
        0,
        "error retained a lease"
    );
    Ok(())
}
