use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
#[test]
fn unreadable_catalog_entry_keeps_its_filesystem_error_through_watch(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::error::Error;
    let root = tempfile::tempdir()?;
    std::os::unix::fs::symlink(root.path().join("absent"), root.path().join("entry"))?;
    let directory = root.path().to_str().ok_or("fixture directory encoding")?;
    let error = Watch::new()
        .track(directory, vec![root.path().to_owned()])
        .err()
        .ok_or("a dangling catalog entry was accepted")?;
    let cause = error
        .source()
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .ok_or("watch refusal lost its I/O cause")?;
    assert_eq!(cause.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(
        error.to_string(),
        format!("catalog entry probe failed: {cause}")
    );
    Ok(())
}

#[tokio::test]
async fn new_edited_and_recreated_skill_folders_invalidate_their_location(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = Scratch(std::env::temp_dir().join(format!(
        "grapt-skill-watch-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir(&root.0)?;
    std::fs::create_dir_all(root.0.join("project"))?;
    std::fs::create_dir_all(root.0.join("home"))?;
    let project = root.0.join("project/.agents/skills");
    let user = root.0.join("home/.agents/skills");
    let directory = root.0.join("project");
    let directory = directory.to_str().ok_or("fixture directory encoding")?;
    let watch = Watch::new();
    watch.track(directory, vec![project.clone(), user.clone()])?;
    assert!(settled(&watch).await, "setup events did not settle");
    async fn changed(
        watch: &Arc<Watch>,
        directory: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let changes = tokio::time::timeout(Duration::from_secs(5), watch.changed()).await?;
        let selected = LocationRef::new(directory, None)?.canonical_id();
        assert!(changes
            .iter()
            .any(|location| location.canonical_id() == selected));
        assert!(settled(watch).await, "skill watches did not settle");
        Ok(())
    }
    for folder in [&project, &user] {
        std::fs::create_dir_all(folder.join("sample"))?;
        let file = folder.join("sample/SKILL.md");
        std::fs::write(&file, "---\nname: sample\ndescription: First\n---\nBody\n")?;
        changed(&watch, directory).await?;
        std::fs::write(&file, "---\nname: sample\ndescription: Edited\n---\nBody\n")?;
        changed(&watch, directory).await?;
        std::fs::remove_dir_all(folder)?;
        changed(&watch, directory).await?;
        std::fs::create_dir_all(folder.join("again"))?;
        std::fs::write(
            folder.join("again/SKILL.md"),
            "---\nname: again\n---\nBody\n",
        )?;
        changed(&watch, directory).await?;
        // Replacement at the same path within one debounce must not leave a
        // native watch attached to the deleted directory.
        std::fs::remove_dir_all(folder)?;
        std::fs::create_dir_all(folder.join("replaced"))?;
        let replacement = folder.join("replaced/SKILL.md");
        std::fs::write(&replacement, "---\nname: replaced\n---\nFirst\n")?;
        changed(&watch, directory).await?;
        std::fs::write(&replacement, "---\nname: replaced\n---\nEdited\n")?;
        changed(&watch, directory).await?;
    }
    Ok(())
}

#[tokio::test]
async fn directories_created_during_registration_remain_watched_after_setup(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = Scratch(std::env::temp_dir().join(format!(
        "grapt-skill-registration-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir(&root.0)?;
    let skills = root.0.join("skills");
    std::fs::create_dir(&skills)?;
    let canonical = std::fs::canonicalize(&skills)?;
    let directory = root.0.to_str().ok_or("fixture directory encoding")?;
    let location = LocationRef::new(directory, None)?;
    let watch = Watch::new();
    let selected = location.canonical_id();
    assert_signal_routing(&root.0, &skills, &location);
    lock(&watch.state).sources.insert(
        selected.clone(),
        (location, BTreeSet::from([skills.clone()])),
    );
    let failed = watch.reconcile_with(&mut lock(&watch.state), false, &mut |_| {
        Err(WatchError::Register(notify::Error::generic(
            "fixture registration interrupted reconciliation",
        )))
    });
    assert!(failed.is_err());
    assert!(lock(&watch.state).registered.is_empty());
    assert!(lock(&watch.signals.scopes).is_empty());
    for (rewatch, name) in [(false, "during-start"), (true, "during-rearm")] {
        let child = skills.join(name);
        let mut created = false;
        watch.reconcile_with(&mut lock(&watch.state), rewatch, &mut |path| {
            if path == canonical {
                std::fs::create_dir(&child).map_err(WatchError::UnreadablePath)?;
                std::fs::write(child.join("SKILL.md"), "Before")
                    .map_err(WatchError::UnreadablePath)?;
                created = true;
            }
            Ok(())
        })?;
        assert!(created, "registration control did not run");
        assert!(
            lock(&watch.state)
                .registered
                .contains(&std::fs::canonicalize(&child)?),
            "directory created during registration escaped the completed watch plan"
        );
        // Settle creation events before the independent edit. The registration
        // assertion above cannot be repaired by asynchronous reconciliation.
        assert!(settled(&watch).await, "registration events did not settle");
        std::fs::write(child.join("SKILL.md"), "Edited after setup")?;
        let changed = tokio::time::timeout(Duration::from_secs(5), watch.changed()).await?;
        assert!(changed.iter().any(|value| value.canonical_id() == selected));
    }
    // A registration can restart the FSEvents stream for every location.
    // Edit the established root while another scope is being registered.
    let other = root.0.join("other");
    std::fs::create_dir(&other)?;
    let other_canonical = std::fs::canonicalize(&other)?;
    let other_location = LocationRef::new(other.to_str().ok_or("fixture path encoding")?, None)?;
    let other_id = other_location.canonical_id();
    lock(&watch.state).sources.insert(
        other_id.clone(),
        (other_location, BTreeSet::from([other.clone()])),
    );
    let mut edited = false;
    watch.reconcile_with(&mut lock(&watch.state), false, &mut |path| {
        if path == other_canonical {
            std::fs::write(
                skills.join("during-start/SKILL.md"),
                "Edited during registration",
            )
            .map_err(WatchError::UnreadablePath)?;
            edited = true;
        }
        Ok(())
    })?;
    assert!(edited, "cross-location registration control did not run");
    assert!(lock(&watch.signals.dirty).contains(&selected));
    assert!(lock(&watch.signals.dirty).contains(&other_id));

    #[cfg(unix)]
    assert_non_unicode_paths_refused(&watch, &skills)?;
    Ok(())
}

/// Ancestor watches also see unrelated activity. Only events under a
/// location's skill roots mark it dirty, and only removal of a watched root
/// schedules a re-arm.
fn assert_signal_routing(root: &Path, skills: &Path, location: &LocationRef) {
    let selected = location.canonical_id();
    let signals = Signals::default();
    lock(&signals.scopes).insert(
        selected.clone(),
        (location.clone(), vec![skills.to_path_buf()]),
    );
    // Unrelated activity must not schedule a re-arm that turns the next
    // catalog read into another invalidation.
    signals.observe(Ok(Event::new(EventKind::Create(
        notify::event::CreateKind::Folder,
    ))
    .add_path(root.join("unrelated"))));
    assert!(lock(&signals.dirty).is_empty());
    assert!(!signals.rewatch.load(Ordering::Acquire));
    signals.observe(Ok(Event::new(EventKind::Modify(
        notify::event::ModifyKind::Data(notify::event::DataChange::Content),
    ))
    .add_path(skills.join("SKILL.md"))));
    assert!(lock(&signals.dirty).contains(&selected));
    assert!(!signals.rewatch.load(Ordering::Acquire));
    lock(&signals.dirty).clear();
    signals.observe(Ok(Event::new(EventKind::Modify(
        notify::event::ModifyKind::Any,
    ))
    .add_path(root.to_path_buf())));
    assert!(lock(&signals.dirty).is_empty());
    assert!(!signals.rewatch.load(Ordering::Acquire));
    signals.observe(Ok(Event::new(EventKind::Modify(
        notify::event::ModifyKind::Any,
    ))
    .add_path(skills.join("SKILL.md"))));
    assert!(lock(&signals.dirty).contains(&selected));
    assert!(!signals.rewatch.load(Ordering::Acquire));
    signals.observe(Ok(Event::new(EventKind::Remove(
        notify::event::RemoveKind::Folder,
    ))
    .add_path(skills.to_path_buf())));
    assert!(signals.rewatch.load(Ordering::Acquire));
}

/// A timeout around changed() can detach its blocking reconciliation while
/// FSEvents has the stream stopped. Only count a quiet interval when there is
/// no work pending, and finish each reconciliation before the next edit.
async fn settled(watch: &Arc<Watch>) -> bool {
    for _ in 0..4 {
        if lock(&watch.signals.dirty).is_empty() {
            tokio::time::sleep(Duration::from_millis(600)).await;
            if lock(&watch.signals.dirty).is_empty() {
                return true;
            }
        }
        if tokio::time::timeout(Duration::from_secs(5), watch.changed())
            .await
            .is_err()
        {
            return false;
        }
    }
    false
}

/// A non-Unicode directory under a watched root refuses reconciliation and
/// is never registered.
#[cfg(unix)]
fn assert_non_unicode_paths_refused(
    watch: &Watch,
    skills: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::ffi::OsStringExt;
    let unsupported = skills.join(std::ffi::OsString::from_vec(vec![b'x', 0xff]));
    match std::fs::create_dir(&unsupported) {
        Ok(()) => {
            let error = watch.reconcile(&mut lock(&watch.state), false);
            assert!(error.is_err_and(|error| error.to_string().contains("Unicode watch paths")));
        }
        // APFS rejects a non-UTF-8 name before the watcher can encounter it.
        #[cfg(target_os = "macos")]
        Err(error) if error.raw_os_error() == Some(92) => {
            assert!(!unsupported.exists());
        }
        Err(error) => return Err(error.into()),
    }
    assert!(!lock(&watch.state).registered.contains(&unsupported));
    Ok(())
}

#[test]
fn ancestry_refusals_distinguish_a_missing_chain_from_a_depth_limit(
) -> Result<(), Box<dyn std::error::Error>> {
    let missing = existing_directory(Path::new(""))
        .err()
        .ok_or("an empty ancestor path was accepted")?;
    assert!(matches!(missing, WatchError::MissingAncestor));

    let root = tempfile::tempdir()?;
    let at_limit = (1..MAX_ANCESTORS).fold(root.path().to_owned(), |path, _| path.join("a"));
    assert_eq!(existing_directory(&at_limit)?, root.path());
    let over_limit = existing_directory(&at_limit.join("a"))
        .err()
        .ok_or("the watch searched beyond its ancestry limit")?;
    assert!(matches!(over_limit, WatchError::AncestryBudget));
    assert_eq!(
        missing.to_string(),
        "skill watch ancestry exceeds 128 directories"
    );
    assert_eq!(over_limit.to_string(), missing.to_string());
    Ok(())
}

/// A reconciliation that keeps failing the same way reports once and goes
/// quiet: watches it rolled back never re-dirty the scopes it serves.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_reconciliation_that_keeps_failing_never_storms_invalidations(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::ffi::OsStringExt;
    let root = tempfile::tempdir()?;
    let skills = root.path().join("skills");
    std::fs::create_dir(&skills)?;
    let directory = root.path().to_str().ok_or("fixture directory encoding")?;
    let watch = Watch::new();
    watch.track(directory, vec![skills.clone()])?;
    assert!(settled(&watch).await, "setup events did not settle");
    // A fresh directory registers before the walk meets one it must refuse.
    std::fs::create_dir(skills.join("a-fresh"))?;
    std::fs::create_dir(skills.join(std::ffi::OsString::from_vec(vec![b'z', 0xff])))?;
    let reported = tokio::time::timeout(Duration::from_secs(5), watch.changed()).await?;
    assert_eq!(reported.len(), 1, "the creation itself is reported");
    assert!(watch.reconcile(&mut lock(&watch.state), false).is_err());
    assert!(
        settled(&watch).await,
        "a failing reconciliation re-dirtied its own scopes"
    );
    Ok(())
}

/// Reconciliation walks directories and calls into the native watcher under
/// the state lock. A debounced batch never does that on an async worker: a
/// single-threaded runtime keeps running while another reconciliation holds
/// the lock.
#[test]
fn a_debounced_reconciliation_never_blocks_the_async_worker(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let skills = root.path().join("skills");
    std::fs::create_dir(&skills)?;
    let directory = root.path().to_str().ok_or("fixture directory encoding")?;
    let watch = Watch::new();
    watch.track(directory, vec![skills])?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let (held, release) = std::sync::mpsc::channel::<()>();
    let (locked, ready) = std::sync::mpsc::channel();
    let holder = std::thread::spawn({
        let watch = Arc::clone(&watch);
        move || {
            let _state = lock(&watch.state);
            let _ready = locked.send(());
            let _released = release.recv_timeout(Duration::from_secs(10));
        }
    });
    ready.recv_timeout(Duration::from_secs(5))?;
    watch.signals.invalidate_all();
    let ticked = runtime.block_on(async {
        let pending = tokio::spawn({
            let watch = Arc::clone(&watch);
            async move { watch.changed().await }
        });
        // Past the debounce, while the reconciliation waits on the lock.
        let started = tokio::time::Instant::now();
        tokio::time::sleep(DEBOUNCE * 3).await;
        let ticked = started.elapsed() < DEBOUNCE * 6;
        let _released = held.send(());
        let changed = tokio::time::timeout(Duration::from_secs(5), pending).await;
        (
            ticked,
            changed.map(|joined| joined.map(|locations| locations.len())),
        )
    });
    holder.join().map_err(|_| "lock holder panicked")?;
    assert!(
        ticked.0,
        "a waiting reconciliation stalled the async worker"
    );
    assert_eq!(ticked.1??, 1);
    Ok(())
}
