//! Skills invalidation.
//! Copyright 2025 OpenAI. Apache-2.0; modified for bounded nonrecursive
//! registrations, the existing catalog scan and service-owned driver.
use grapt_types::{ClockAuthority, EventId, IdAuthority, LocationId, LocationRef};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug, thiserror::Error)]
pub(super) enum WatchError {
    #[error("{0}")]
    CatalogWalk(#[from] grapt_extensions::catalog_markdown::CatalogWalkError),
    #[error("skill watch task did not finish: {0}")]
    Task(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Location(#[from] grapt_types::LocationRefError),
    #[error("skill watcher unavailable: {0}")]
    Backend(#[source] notify::Error),
    #[error("skill directory watch unavailable: {0}")]
    Register(#[source] notify::Error),
    #[error("skill directory unwatch unavailable: {0}")]
    Unregister(#[source] notify::Error),
    #[error("skill watch parent is unreadable: {0}")]
    UnreadableParent(#[source] std::io::Error),
    #[error("skill watch path is unreadable: {0}")]
    UnreadablePath(#[source] std::io::Error),
    #[error("skill watch ancestor is unreadable: {0}")]
    UnreadableAncestor(#[source] std::io::Error),
    #[error("skill watch ancestry changed")]
    AncestryChanged(#[source] std::path::StripPrefixError),
    #[error("{0}")]
    Timestamp(&'static str),
    #[error("{0}")]
    Publication(#[from] grapt_api::SseError),
    #[error("automatic skill refresh exceeds 32 locations")]
    LocationBudget,
    #[error("automatic skill refresh exceeds 512 sources at this location")]
    SourceBudget,
    #[error("skill watcher is absent")]
    MissingBackend,
    #[error("automatic skill refresh requires Unicode watch paths")]
    NonUnicodeWatchPath,
    #[error("automatic skill refresh exceeds 4096 directories")]
    DirectoryBudget,
    #[error("automatic skill refresh exceeds 4096 registrations")]
    RegistrationBudget,
    #[error("skill watch ancestry exceeds 128 directories")]
    AncestryBudget,
    #[error("skill watch ancestry exceeds 128 directories")]
    MissingAncestor,
    #[error("skill watch ancestor is not a directory")]
    AncestorNotDirectory,
    #[error("skill refresh identity was refused")]
    InvalidEventId,
}

const MAX_LOCATIONS: usize = 32;
const MAX_SOURCES: usize = 512;
const MAX_WATCHES: usize = 4096;
const MAX_ANCESTORS: usize = 128;
const DEBOUNCE: Duration = Duration::from_millis(250);

type Sources = BTreeMap<LocationId, (LocationRef, BTreeSet<PathBuf>)>;
type Scopes = BTreeMap<LocationId, (LocationRef, Vec<PathBuf>)>;
#[derive(Default)]
struct Signals {
    scopes: Mutex<Scopes>,
    dirty: Mutex<BTreeSet<LocationId>>,
    changed: Notify,
    rewatch: AtomicBool,
    warned: AtomicBool,
}
#[derive(Default)]
struct State {
    backend: Option<RecommendedWatcher>,
    sources: Sources,
    registered: BTreeSet<PathBuf>,
}
pub(super) struct Watch {
    state: Mutex<State>,
    signals: Arc<Signals>,
}
impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillWatcher").finish_non_exhaustive()
    }
}
fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
impl Watch {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            signals: Arc::default(),
        })
    }

    /// Register before reading skill files, so a change during that read also
    /// invalidates the completed response. Session-local configured roots at
    /// the same location are retained together, within the catalog's bound.
    pub fn track(&self, directory: &str, roots: Vec<PathBuf>) -> Result<(), WatchError> {
        let location = LocationRef::new(directory, None)?;
        let id = location.canonical_id();
        let mut state = lock(&self.state);
        if !state.sources.contains_key(&id) && state.sources.len() >= MAX_LOCATIONS {
            return Err(WatchError::LocationBudget);
        }
        let mut roots: BTreeSet<_> = roots.into_iter().collect();
        if let Some((_, previous)) = state.sources.get(&id) {
            roots.extend(previous.iter().cloned());
        }
        if roots.len() > MAX_SOURCES {
            return Err(WatchError::SourceBudget);
        }
        let previous = state.sources.insert(id.clone(), (location, roots));
        match self.reconcile(&mut state, false) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.signals.warn_once(&error);
                if let Some(previous) = previous {
                    state.sources.insert(id, previous);
                } else {
                    state.sources.remove(&id);
                }
                Err(error)
            }
        }
    }

    fn reconcile(&self, state: &mut State, rewatch: bool) -> Result<(), WatchError> {
        self.reconcile_with(state, rewatch, &mut |_| Ok(()))
    }

    fn reconcile_with(
        &self,
        state: &mut State,
        rewatch: bool,
        after_watch: &mut impl FnMut(&Path) -> Result<(), WatchError>,
    ) -> Result<(), WatchError> {
        let mut registrations_changed = false;
        let prior_scopes = lock(&self.signals.scopes).clone();
        let mut added = Vec::new();
        let result = (|| {
            let scopes = watch_scopes(&state.sources)?;
            if state.backend.is_none() {
                let signals = Arc::clone(&self.signals);
                state.backend = Some(
                    notify::recommended_watcher(move |event| signals.observe(event))
                        .map_err(WatchError::Backend)?,
                );
            }
            // Publish before installing watches; callbacks never take the state
            // mutex, including when the SDK calls one synchronously during watch.
            *lock(&self.signals.scopes) = scopes;
            let backend = state.backend.as_mut().ok_or(WatchError::MissingBackend)?;
            let mut batch = Batch::new(backend, &mut state.registered, rewatch);
            let planned = self.plan(&state.sources, &mut batch, after_watch);
            let (committed, changed, installed) = batch.finish(planned);
            registrations_changed = changed;
            added = installed;
            committed
        })();
        if result.is_err() {
            *lock(&self.signals.scopes) = prior_scopes;
            if let Some(backend) = state.backend.as_mut() {
                let mut paths = backend.paths_mut();
                for path in added.into_iter().rev() {
                    match unwatch(&mut *paths, &path) {
                        Ok(()) => {
                            state.registered.remove(&path);
                        }
                        Err(error) => self.signals.warn_once(&error),
                    }
                }
                if let Err(error) = paths.commit() {
                    self.signals.warn_once(&WatchError::Register(error));
                }
            }
        }
        if result.is_ok() && registrations_changed {
            // FSEvents restarts its entire stream with SinceNow on registration
            // changes. Invalidate every scope after the final restart; the next
            // bounded reconciliation/catalog read covers edits and new
            // directories whose native events fell in that gap. A failure is
            // reported instead: invalidating would rerun the same failing
            // reconciliation every debounce, forever.
            self.signals.invalidate_all();
        }
        result
    }

    /// Register every directory the sources need, each after its ancestors
    /// and before its children are enumerated, and drop the rest.
    fn plan(
        &self,
        sources: &Sources,
        batch: &mut Batch<'_>,
        after_watch: &mut impl FnMut(&Path) -> Result<(), WatchError>,
    ) -> Result<(), WatchError> {
        for (id, (_, roots)) in sources {
            for root in roots {
                let parent = existing_directory(root.parent().unwrap_or(root))?;
                let parent = std::fs::canonicalize(parent).map_err(WatchError::UnreadableParent)?;
                let ancestors = parent
                    .ancestors()
                    .take(MAX_ANCESTORS + 1)
                    .collect::<Vec<_>>();
                if ancestors.len() > MAX_ANCESTORS {
                    return Err(WatchError::AncestryBudget);
                }
                // Keep ancestor coverage for incremental backends and observe
                // creation of an initially missing skill root.
                for ancestor in ancestors.into_iter().rev() {
                    batch.install(ancestor, after_watch)?;
                }
                // Reuse the bounded catalog walk, installing each watch before
                // enumerating its children rather than registering a stale plan.
                grapt_extensions::catalog_markdown::watch_directories(root, &mut |path| {
                    let mut scopes = lock(&self.signals.scopes);
                    if let Some((_, matched)) = scopes.get_mut(id) {
                        if !matched.iter().any(|root| path.starts_with(root)) {
                            matched.push(path.to_path_buf());
                        }
                    }
                    drop(scopes);
                    batch.install(path, after_watch)
                })?;
            }
        }
        batch.remove_unplanned()
    }

    async fn changed(self: &Arc<Self>) -> Vec<LocationRef> {
        loop {
            let notified = self.signals.changed.notified();
            if lock(&self.signals.dirty).is_empty() {
                notified.await;
            }
            tokio::time::sleep(DEBOUNCE).await;
            let dirty = std::mem::take(&mut *lock(&self.signals.dirty));
            if dirty.is_empty() {
                continue;
            }
            // Reconciliation walks directories and calls into the native
            // watcher under the state lock: never on an async worker.
            let watch = Arc::clone(self);
            match tokio::task::spawn_blocking(move || watch.settle(dirty)).await {
                Ok(locations) => return locations,
                Err(error) => {
                    // The hint is lost; reopening or completion rescans.
                    self.signals.warn_once(&WatchError::Task(error));
                    return Vec::new();
                }
            }
        }
    }

    /// Re-arm watches for a debounced batch and name the locations it dirtied.
    fn settle(&self, dirty: BTreeSet<LocationId>) -> Vec<LocationRef> {
        let mut state = lock(&self.state);
        let rewatch = self.signals.rewatch.swap(false, Ordering::AcqRel);
        if let Err(error) = self.reconcile(&mut state, rewatch) {
            self.signals.warn_once(&error);
        }
        dirty
            .into_iter()
            .filter_map(|id| state.sources.get(&id).map(|(location, _)| location.clone()))
            .collect()
    }
}

impl Signals {
    fn invalidate_all(&self) {
        let scopes = lock(&self.scopes);
        let mut dirty = lock(&self.dirty);
        dirty.extend(scopes.keys().cloned());
        if !dirty.is_empty() {
            self.changed.notify_one();
        }
    }

    fn warn_once(&self, error: &dyn std::fmt::Display) {
        if !self.warned.swap(true, Ordering::AcqRel) {
            crate::diagnostics::report(format!(
                "Automatic skill refresh unavailable; reopening / completion rescans: {}",
                error.to_string().chars().take(512).collect::<String>()
            ));
        }
    }
    fn observe(&self, event: notify::Result<Event>) {
        let event = match event {
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => return,
            Ok(event) => Some(event),
            Err(error) => {
                self.warn_once(&error);
                None
            }
        };
        // A path can be removed and recreated before debounce ends. Its
        // spelling stays the same while the native watch still names the old
        // directory, so structural events must re-arm existing registrations.
        // Windows reports ordinary writes as Modify(Any), including metadata
        // changes on shared ancestors. They invalidate content inside a root,
        // but cannot replace a directory watch or invalidate sibling roots.
        let structural = event.as_ref().is_none_or(|event| {
            event.need_rescan()
                || !matches!(
                    event.kind,
                    EventKind::Modify(
                        notify::event::ModifyKind::Any | notify::event::ModifyKind::Data(_)
                    )
                )
        });
        let scopes = lock(&self.scopes);
        let mut dirty = lock(&self.dirty);
        for (id, (_, roots)) in &*scopes {
            let relevant = event.as_ref().is_none_or(|event| {
                event.need_rescan()
                    || event.paths.len() > 64
                    || event.paths.iter().any(|path| {
                        roots.iter().any(|root| {
                            path.starts_with(root) || (structural && root.starts_with(path))
                        })
                    })
            });
            if relevant {
                if structural {
                    self.rewatch.store(true, Ordering::Release);
                }
                dirty.insert(id.clone());
            }
        }
        if !dirty.is_empty() {
            self.changed.notify_one();
        }
    }
}

/// One reconciliation's native watch changes. FSEvents stops and restarts
/// its stream once for the whole batch instead of once per directory, each
/// stop waiting on its run loop; other backends apply each change as it is
/// made, so a directory is still watched before its children are read there.
/// The batch is always committed, so a failed plan never leaves the stream
/// stopped.
struct Batch<'a> {
    paths: Box<dyn notify::PathsMut + 'a>,
    registered: &'a mut BTreeSet<PathBuf>,
    plan: BTreeSet<PathBuf>,
    added: Vec<PathBuf>,
    rewatch: bool,
    changed: bool,
}

impl<'a> Batch<'a> {
    fn new(
        backend: &'a mut RecommendedWatcher,
        registered: &'a mut BTreeSet<PathBuf>,
        rewatch: bool,
    ) -> Self {
        Self {
            paths: backend.paths_mut(),
            registered,
            plan: BTreeSet::new(),
            added: Vec::new(),
            rewatch,
            changed: false,
        }
    }

    fn install(
        &mut self,
        path: &Path,
        after_watch: &mut impl FnMut(&Path) -> Result<(), WatchError>,
    ) -> Result<(), WatchError> {
        if path.to_str().is_none() {
            return Err(WatchError::NonUnicodeWatchPath);
        }
        if !self.plan.insert(path.to_path_buf()) {
            return Ok(());
        }
        if self.plan.len() > MAX_WATCHES {
            return Err(WatchError::DirectoryBudget);
        }
        // Re-arm one directory at a time, after its ancestors. The volume
        // root retains its registration. Stream-wide backend gaps are
        // covered by the invalidation after this batch.
        let known = self.registered.contains(path);
        if self.rewatch && path.parent().is_some() && known {
            self.changed = true;
            unwatch(&mut *self.paths, path)?;
            self.registered.remove(path);
        }
        if !self.registered.contains(path) {
            if self.registered.len() >= MAX_WATCHES {
                return Err(WatchError::RegistrationBudget);
            }
            self.paths
                .add(path, RecursiveMode::NonRecursive)
                .map_err(WatchError::Register)?;
            self.changed = true;
            self.registered.insert(path.to_path_buf());
            if !known {
                self.added.push(path.to_path_buf());
            }
            after_watch(path)?;
        }
        Ok(())
    }

    fn remove_unplanned(&mut self) -> Result<(), WatchError> {
        for path in self
            .registered
            .difference(&self.plan)
            .cloned()
            .collect::<Vec<_>>()
        {
            self.changed = true;
            unwatch(&mut *self.paths, &path)?;
            self.registered.remove(&path);
        }
        Ok(())
    }

    /// Commit whatever the plan reached; the outcome, whether registrations
    /// changed, and the paths newly watched, for a rollback to undo.
    fn finish(
        self,
        planned: Result<(), WatchError>,
    ) -> (Result<(), WatchError>, bool, Vec<PathBuf>) {
        let committed = self.paths.commit().map_err(WatchError::Register);
        (planned.and(committed), self.changed, self.added)
    }
}

fn watch_scopes(sources: &Sources) -> Result<Scopes, WatchError> {
    let mut scopes = BTreeMap::new();
    for (id, (location, roots)) in sources {
        let mut matched = BTreeSet::new();
        for root in roots {
            matched.insert(root.clone());
            let ancestor = existing_directory(root)?;
            let suffix = root
                .strip_prefix(&ancestor)
                .map_err(WatchError::AncestryChanged)?;
            let canonical = std::fs::canonicalize(&ancestor).map_err(WatchError::UnreadablePath)?;
            matched.insert(canonical.join(suffix));
        }
        scopes.insert(
            id.clone(),
            (location.clone(), matched.into_iter().collect()),
        );
    }
    Ok(scopes)
}

fn unwatch(paths: &mut dyn notify::PathsMut, path: &Path) -> Result<(), WatchError> {
    match paths.remove(path) {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.kind, notify::ErrorKind::WatchNotFound) => Ok(()),
        Err(error) => Err(WatchError::Unregister(error)),
    }
}

fn existing_directory(path: &Path) -> Result<PathBuf, WatchError> {
    let mut ancestors = path.ancestors();
    for ancestor in ancestors.by_ref().take(MAX_ANCESTORS) {
        match std::fs::metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() => return Ok(ancestor.to_path_buf()),
            Ok(_) => return Err(WatchError::AncestorNotDirectory),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(WatchError::UnreadableAncestor(error)),
        }
    }
    if ancestors.next().is_some() {
        Err(WatchError::AncestryBudget)
    } else {
        Err(WatchError::MissingAncestor)
    }
}

pub(super) struct Drive {
    watch: Arc<Watch>,
    ids: Arc<grapt_store::OsRandomIds>,
    clock: Arc<grapt_store::SystemClock>,
    hub: Arc<grapt_api::DogfoodEventHub>,
}
impl Drive {
    /// A drive publishing this watch's changes as skill refresh hints.
    pub(crate) fn new(
        watch: Arc<Watch>,
        ids: Arc<grapt_store::OsRandomIds>,
        clock: Arc<grapt_store::SystemClock>,
        hub: Arc<grapt_api::DogfoodEventHub>,
    ) -> Self {
        Self {
            watch,
            ids,
            clock,
            hub,
        }
    }

    pub async fn run(&self) {
        loop {
            for location in self.watch.changed().await {
                if let Err(error) = self.emit(&location) {
                    crate::diagnostics::report(format!("Skill refresh hint unavailable: {error}"));
                }
            }
        }
    }
    fn emit(&self, location: &LocationRef) -> Result<(), WatchError> {
        use grapt_api::wire::{DogfoodEvent, FiniteF64, LiveEvent, SkillsChangedData, WireId};
        let id = WireId::<EventId>::parse(format!("evt_{}", self.ids.mint().as_str()))
            .ok_or(WatchError::InvalidEventId)?;
        let created = FiniteF64::try_new(self.clock.now().as_millis() as f64)
            .map_err(WatchError::Timestamp)?;
        let event = DogfoodEvent::SkillsChanged(LiveEvent::new(id, created, SkillsChangedData {}));
        self.hub
            .publish_at(&event, location)
            .map(|_| ())
            .map_err(WatchError::from)
    }
}

#[cfg(test)]
mod tests;
