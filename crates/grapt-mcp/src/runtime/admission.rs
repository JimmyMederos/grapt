//! Reserve startup outside the registry lock, then fence its installation.
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::retry::{Backoff, ROUND_BUDGET};
use super::{
    next_read_ordinal, retire, roots, Declaration, McpRegistry, Place, RuntimeEdit, ServerEntry,
};

pub(crate) struct StartupSelection<'a> {
    pub(crate) publication: bool,
    pub(crate) directory: &'a str,
    pub(crate) server: Option<&'a str>,
    /// The registration this starts, which its Session may since have dropped.
    pub(crate) edit: Option<&'a RuntimeEdit>,
    pub(crate) human_wait: &'a crate::client::HumanWait,
}

impl McpRegistry {
    /// Unlike status polling, prompt publication can join a start already in
    /// flight. Report names still missing at the deadline separately from
    /// servers that completed discovery with zero tools.
    pub async fn with_tool_catalog_at<T>(
        &self,
        location: &str,
        directory: &str,
        declared: &BTreeMap<String, Declaration>,
        required_continuity: bool,
        producer: Option<&Arc<std::sync::atomic::AtomicBool>>,
        read: impl FnOnce(&BTreeMap<String, ServerEntry>, &[String]) -> T,
    ) -> T {
        with_status_with_wait(
            self,
            location,
            declared,
            required_continuity,
            producer.map(Arc::downgrade),
            StartupSelection {
                publication: true,
                directory,
                server: None,
                edit: None,
                human_wait: &crate::client::HumanWait::default(),
            },
            read,
        )
        .await
    }

    /// Start what `edit` registered at `location`, and whatever is configured
    /// there. A Session that let go of `location` since is refused before
    /// anything is held or started for it; one that does so while this
    /// connects retires what it started.
    pub async fn start_registered(
        &self,
        location: &str,
        edit: Option<&RuntimeEdit>,
        directory: &str,
        roots: &roots::Config,
        declared: &BTreeMap<String, Declaration>,
        revision: roots::Revision,
    ) -> Result<(), roots::RootAuthorityError> {
        self.configure(location, edit, roots, declared, revision)
            .await?;
        let startup = StartupSelection {
            publication: false,
            directory,
            server: None,
            edit,
            human_wait: &crate::client::HumanWait::default(),
        };
        let started = |_: &BTreeMap<String, ServerEntry>, _: &[String]| ();
        with_status_with_wait(self, location, declared, false, None, startup, started).await;
        Ok(())
    }
}

/// Refresh healthy connections and retry recoverable failures. Dropping this
/// future also drops its reservation tokens: the next refresh can proceed
/// without an async destructor or a detached cleanup task.
pub(crate) async fn with_status<T>(
    registry: &McpRegistry,
    location: &str,
    directory: &str,
    declared: &BTreeMap<String, Declaration>,
    required_continuity: bool,
    producer: Option<Weak<std::sync::atomic::AtomicBool>>,
    read: impl FnOnce(&BTreeMap<String, ServerEntry>) -> T,
) -> T {
    let human_wait = crate::client::HumanWait::default();
    with_status_with_wait(
        registry,
        location,
        declared,
        required_continuity,
        producer,
        StartupSelection {
            publication: false,
            directory,
            server: None,
            edit: None,
            human_wait: &human_wait,
        },
        |entries, _| read(entries),
    )
    .await
}

/// A re-admitted call supplies its active clock and starts only its own server.
pub(crate) async fn with_status_with_wait<T>(
    registry: &McpRegistry,
    location: &str,
    declared: &BTreeMap<String, Declaration>,
    required_continuity: bool,
    producer: Option<Weak<std::sync::atomic::AtomicBool>>,
    startup: StartupSelection<'_>,
    read: impl FnOnce(&BTreeMap<String, ServerEntry>, &[String]) -> T,
) -> T {
    let StartupSelection {
        publication,
        directory,
        server: only_server,
        edit,
        human_wait,
    } = startup;
    let _notify = NotifyOnDrop(&registry.changed);
    // All attempts reserved by this catalog read share one finite human
    // allowance and one pause signal observed by enclosing active deadlines.
    let _joined = only_server.map(|_| super::nested_startup::join(human_wait));
    let (incarnation, attempts, expected) = {
        let mut locations = registry.entries.lock().await;
        // Read under the registry lock: a Session ended meanwhile must not
        // have its servers started again from an older copy.
        let runtime = {
            let runtime = registry.runtime.borrow();
            if edit.is_some_and(|edit| !runtime.may_start(edit, location)) {
                return read(&BTreeMap::new(), &[]);
            }
            runtime.at(location)
        };
        if !registry.make_room(&mut locations, location) {
            return read(&over_capacity(declared, &runtime), &[]);
        }
        let held = locations.entry(location.to_owned()).or_default();
        let same_placement = held.directory.is_empty() || held.is_at(directory);
        held.directory = directory.to_owned();
        held.last_read = next_read_ordinal();
        held.last_read_ms = registry.clock.now().as_millis();
        if held.incarnation == 0 {
            held.incarnation = next_read_ordinal();
        }
        let mut desired = declared.clone();
        desired.extend(runtime);
        keep_unchanged(held, &desired, same_placement);
        // This is the latest declaration snapshot, including starts still in
        // flight. A later refresh can withdraw or replace a reserved name.
        bind_producer(held, &desired, required_continuity, producer);
        held.declarations = desired.clone();
        let now = registry.clock.now().as_millis();
        let attempts = reserve_attempts(held, &desired, now, &startup);
        (held.incarnation, attempts, publication.then_some(desired))
    };
    let (retries, initial): (Vec<_>, Vec<_>) =
        attempts.into_iter().partition(|attempt| attempt.retry);
    // New declarations retain their separate startup and catalog budgets.
    // They are never delayed by recovery of previously failed connections.
    for attempt in initial {
        let retry_handshake = required_continuity
            && attempt.name == "stateengine"
            && matches!(attempt.declaration, Declaration::Local { .. });
        connect_attempt(registry, location, incarnation, attempt, retry_handshake).await;
    }
    // Bound active recovery work, including backoff and installation, while
    // honoring the channel's separately bounded human allowance.
    let _ = async {
        human_wait
            .deadline(ROUND_BUDGET)?
            .timeout(async {
                for attempt in retries {
                    connect_attempt(registry, location, incarnation, attempt, false).await;
                }
            })
            .await
    }
    .await;
    let Some(expected) = expected else {
        let locations = registry.entries.lock().await;
        return match locations.get(location) {
            Some(held) => read(&held.entries, &[]),
            None => read(&BTreeMap::new(), &[]),
        };
    };
    read_catalog(registry, location, directory, incarnation, expected, read).await
}

/// Never borrow another configuration's routes after waiting for a peer.
/// A cancelled starter can leave a missing entry until the next admission.
async fn read_catalog<T>(
    registry: &McpRegistry,
    location: &str,
    directory: &str,
    incarnation: u64,
    expected: BTreeMap<String, Declaration>,
    read: impl FnOnce(&BTreeMap<String, ServerEntry>, &[String]) -> T,
) -> T {
    let current = |held: &&super::LocationConnections| {
        held.incarnation == incarnation && held.is_at(directory) && held.declarations == expected
    };
    let deadline = tokio::time::Instant::now() + ROUND_BUDGET;
    let mut refreshed = false;
    loop {
        // Register before inspecting leases to avoid missing an installation.
        let changed = registry.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let locations = registry.entries.lock().await;
        let Some(held) = locations.get(location).filter(current) else {
            return read(&BTreeMap::new(), &expected.into_keys().collect::<Vec<_>>());
        };
        let starting = |name: &String| {
            held.starting
                .get(name)
                .is_some_and(|token| token.strong_count() != 0)
        };
        if expected.keys().any(starting) && tokio::time::Instant::now() < deadline {
            drop(locations);
            let _ = tokio::time::timeout_at(deadline, changed).await;
            continue;
        }
        if !refreshed && held.entries.values().any(tools_pending) {
            drop(locations);
            registry.refresh_changed_tools(location, incarnation).await;
            refreshed = true;
            continue;
        }
        let pending = expected
            .keys()
            .filter(|name| starting(name) || held.entries.get(*name).is_none_or(tools_pending))
            .cloned()
            .collect::<Vec<_>>();
        return read(&held.entries, &pending);
    }
}

fn tools_pending(entry: &ServerEntry) -> bool {
    matches!(entry, ServerEntry::Live(live) if live.tools_pending() && live.observed_unusable().is_none())
}

/// Every declared server reads as unusable when the location bound is full.
fn over_capacity(
    declared: &BTreeMap<String, Declaration>,
    runtime: &BTreeMap<String, Declaration>,
) -> BTreeMap<String, ServerEntry> {
    declared
        .keys()
        .chain(runtime.keys())
        .map(|name| {
            (
                name.clone(),
                ServerEntry::unusable(crate::session::Unusable::Failed(
                    "MCP location capacity reached".into(),
                )),
            )
        })
        .collect()
}

/// Keep only connections, starts and backoffs whose declaration and placement
/// are unchanged; retire the rest.
fn keep_unchanged(
    held: &mut super::LocationConnections,
    desired: &BTreeMap<String, Declaration>,
    same_placement: bool,
) {
    let declarations = &held.declarations;
    let unchanged = |name: &String| {
        same_placement
            && declarations
                .get(name)
                .is_some_and(|old| desired.get(name) == Some(old))
    };
    held.entries.retain(|name, entry| {
        let keep = unchanged(name);
        if !keep {
            retire(entry);
        }
        keep
    });
    held.starting.retain(|name, token| {
        let keep = unchanged(name) && token.strong_count() != 0;
        if !keep {
            if let Some(token) = token.upgrade() {
                token.retire();
            }
        }
        keep
    });
    held.backoff.retain(|name, _| unchanged(name));
}

/// Bind the continuity producer to a declared, enabled StateEngine server,
/// or drop the binding when none is declared.
fn bind_producer(
    held: &mut super::LocationConnections,
    desired: &BTreeMap<String, Declaration>,
    required_continuity: bool,
    producer: Option<Weak<std::sync::atomic::AtomicBool>>,
) {
    if desired
        .get("stateengine")
        .is_none_or(|declaration| matches!(declaration, Declaration::Disabled))
    {
        held.bound_producer = None;
    } else if required_continuity
        && producer
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|token| token.load(std::sync::atomic::Ordering::Acquire))
    {
        // An older refresh may arrive after its same-key successor. An
        // invalidated token cannot replace current producer ownership.
        held.bound_producer = producer;
    }
}

/// Reserve a start for every desired server that has no usable connection
/// and no start in flight, limited to `only_server` when one is named.
fn reserve_attempts(
    held: &mut super::LocationConnections,
    desired: &BTreeMap<String, Declaration>,
    now: i64,
    start: &StartupSelection<'_>,
) -> Vec<Attempt> {
    let mut attempts = Vec::new();
    for (name, declaration) in desired {
        if start.server.is_some_and(|server| server != name.as_str()) {
            continue;
        }
        if held.starting.contains_key(name) {
            continue;
        }
        let retry = held
            .entries
            .get(name)
            .is_some_and(|entry| retryable(declaration, entry));
        if held.entries.contains_key(name) && !retry {
            continue;
        }
        if retry && !held.backoff.contains_key(name) {
            held.backoff
                .insert(name.clone(), Backoff::failed(None, now));
        }
        // A prolonged outage must not spend the entire round asleep or
        // delay healthy siblings on every prompt. Join only the first second.
        if retry
            && matches!(declaration, Declaration::Remote { .. })
            && held.backoff[name].remaining(now) > Duration::from_secs(1)
        {
            continue;
        }
        let token = Arc::new(super::startup_lease::StartupLease::with_human_wait(
            start.human_wait.clone(),
        ));
        held.starting.insert(name.clone(), Arc::downgrade(&token));
        attempts.push(Attempt {
            name: name.clone(),
            declaration: declaration.clone(),
            token,
            retry,
            directory: start.directory.to_owned(),
        });
    }
    attempts
}

async fn connect_attempt(
    registry: &McpRegistry,
    location: &str,
    incarnation: u64,
    attempt: Attempt,
    retry_handshake: bool,
) {
    let delay = {
        let locations = registry.entries.lock().await;
        locations
            .get(location)
            .filter(|held| current(held, incarnation, &attempt))
            .map(|held| {
                held.backoff
                    .get(&attempt.name)
                    .map_or(Duration::ZERO, |backoff| {
                        backoff.remaining(registry.clock.now().as_millis())
                    })
            })
    };
    let Some(delay) = delay else {
        return;
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    {
        let mut locations = registry.entries.lock().await;
        let Some(held) = locations
            .get_mut(location)
            .filter(|held| current(held, incarnation, &attempt))
        else {
            return;
        };
        retire_dead_child(held, &attempt.name);
    }
    let Some(mut entry) = connect_reserved(registry, location, &attempt).await else {
        return;
    };
    if retry_handshake && handshake_timed_out(&entry) {
        match retry_reserved(registry, location, incarnation, &attempt).await {
            Ok(Some(replacement)) => entry = replacement,
            Ok(None) => {
                retire(&entry);
                return;
            }
            // The first failure remains accurate when the bounded retry ends
            // without a new observation. Dropping connect reaps its child.
            Err(_) => {}
        }
    }
    let mut locations = registry.entries.lock().await;
    let Some(held) = locations
        .get_mut(location)
        .filter(|held| current(held, incarnation, &attempt))
    else {
        retire(&entry);
        return;
    };
    held.starting.remove(&attempt.name);
    registry.changed.notify_waiters();
    if retryable(&attempt.declaration, &entry) {
        let previous = held.backoff.get(&attempt.name).copied();
        held.backoff.insert(
            attempt.name.clone(),
            Backoff::failed(previous, registry.clock.now().as_millis()),
        );
    } else {
        held.backoff.remove(&attempt.name);
    }
    if let Some(previous) = held.entries.insert(attempt.name, entry) {
        retire(&previous);
    }
}

/// Retire a dead child before trying to admit its replacement. Keep its
/// failure visible, without retaining its connection slot.
fn retire_dead_child(held: &mut super::LocationConnections, name: &str) {
    let Some(ServerEntry::Live(live)) = held.entries.get(name) else {
        return;
    };
    let reason = live
        .observed_unusable()
        .unwrap_or(crate::session::Unusable::Disconnected);
    let previous = held
        .entries
        .insert(name.to_owned(), ServerEntry::unusable(reason));
    if let Some(previous) = previous {
        retire(&previous);
    }
}

fn handshake_timed_out(entry: &ServerEntry) -> bool {
    matches!(
        entry,
        ServerEntry::Unusable(
            crate::session::Unusable::TimedOut,
            Some(super::StartPhase::Handshake),
            _
        )
    )
}

/// Initialization has no admitted tool effect to replay. Keep this exact
/// reservation across one bounded retry; a concurrent refresh cannot start
/// another child, and a replacement invalidates our token. `Ok(None)` means
/// the reservation was superseded; `Err` means the human-bounded round ended.
async fn retry_reserved(
    registry: &McpRegistry,
    location: &str,
    incarnation: u64,
    attempt: &Attempt,
) -> Result<Option<ServerEntry>, crate::client::HttpError> {
    attempt
        .token
        .human_wait()
        .deadline(ROUND_BUDGET)?
        .timeout(async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            {
                let locations = registry.entries.lock().await;
                if !locations
                    .get(location)
                    .is_some_and(|held| current(held, incarnation, attempt))
                {
                    return None;
                }
            }
            connect_reserved(registry, location, attempt).await
        })
        .await
}

struct Attempt {
    name: String,
    declaration: Declaration,
    token: Arc<super::startup_lease::StartupLease>,
    retry: bool,
    directory: String,
}

async fn connect_reserved(
    registry: &McpRegistry,
    location: &str,
    attempt: &Attempt,
) -> Option<ServerEntry> {
    let place = Place {
        key: location,
        directory: &attempt.directory,
        server: &attempt.name,
    };
    tokio::select! {
        biased;
        _ = attempt.token.retired() => None,
        entry = registry.connect(place, &attempt.declaration, Arc::clone(&attempt.token)) => {
            Some(entry)
        }
    }
}

fn current(held: &super::LocationConnections, incarnation: u64, attempt: &Attempt) -> bool {
    held.incarnation == incarnation
        && held.declarations.get(&attempt.name) == Some(&attempt.declaration)
        && held
            .starting
            .get(&attempt.name)
            .and_then(Weak::upgrade)
            .is_some_and(|token| Arc::ptr_eq(&token, &attempt.token))
}

fn retryable(declaration: &Declaration, entry: &ServerEntry) -> bool {
    use crate::session::Unusable;
    // The HTTP bridge closes on transport failures (including HTTP 503).
    // Retirement after a protocol refusal must not turn it into a retry.
    let can_retry = |reason: &Unusable| match reason {
        Unusable::Disabled => false,
        Unusable::Disconnected | Unusable::TimedOut => true,
        Unusable::Failed(_) => matches!(declaration, Declaration::Local { .. }),
    };
    match entry {
        ServerEntry::Disabled => false,
        ServerEntry::Unusable(reason, ..) => can_retry(reason),
        ServerEntry::Live(live) => live.observed_unusable().as_ref().is_some_and(can_retry),
    }
}

// Wake queued calls on installation or canceled startup; the weak reservation
// still decides which caller may connect. No detached waiter owns the registry.
struct NotifyOnDrop<'a>(&'a tokio::sync::Notify);
impl Drop for NotifyOnDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

/// Only an unsent call may enter recovery. Reserve the currently approved
/// declaration through ordinary admission, within the original active call
/// deadline. Return excluded human time so the caller does not charge it again.
pub(crate) async fn recover_queued(
    registry: &McpRegistry,
    location: &str,
    server: &str,
    approved: &super::LaunchIdentity,
    budget: Duration,
) -> Result<Duration, super::McpCallRefusal> {
    use super::{McpCallRefusal as E, ServerEntry};
    // This guard outlives the recovery future and its reservation token, so
    // cancellation also wakes callers that were joining our startup.
    let _notify = NotifyOnDrop(&registry.changed);
    let started = tokio::time::Instant::now();
    let mut human_paused = Duration::ZERO;
    let mut attempted = false;
    loop {
        let notified = registry.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let (attempt, human_wait) = {
            let remaining = budget.saturating_sub(started.elapsed().saturating_sub(human_paused));
            let mut locations = tokio::time::timeout(remaining, registry.entries.lock())
                .await
                .map_err(|_| E::TimedOut)?;
            let held = locations
                .get_mut(location)
                .ok_or_else(|| E::NoSuchLocation(location.to_owned()))?;
            if held.declarations.get(server) != Some(approved.declaration.as_ref()) {
                return Err(E::ConnectionReplaced {
                    approved: super::describe_launch(approved),
                    current: "server declaration changed or retired while queued".to_owned(),
                });
            }
            if let Some(ServerEntry::Live(live)) = held.entries.get(server) {
                if !live.io.is_retired() && live.observed_unusable().is_none() {
                    return Ok(human_paused);
                }
            }
            if let Some(token) = held.starting.get(server).and_then(Weak::upgrade) {
                // Observing a pause must not keep a weak startup reservation
                // alive after its actual connection owner has been dropped.
                (None, token.server_human_wait().clone())
            } else {
                // Never republish a cloned configuration snapshot: another
                // refresh may have withdrawn it while this call waited.
                if attempted || !matches!(approved.declaration.as_ref(), Declaration::Local { .. })
                {
                    return Err(E::NotConnected(crate::session::Unusable::Disconnected));
                }
                let token = Arc::new(super::startup_lease::StartupLease::new());
                let human_wait = token.server_human_wait().clone();
                held.starting
                    .insert(server.to_owned(), Arc::downgrade(&token));
                (
                    Some((
                        held.incarnation,
                        Attempt {
                            name: server.to_owned(),
                            declaration: approved.declaration.as_ref().clone(),
                            token,
                            retry: true,
                            directory: held.directory.clone(),
                        },
                    )),
                    human_wait,
                )
            }
        };
        let remaining = budget.saturating_sub(started.elapsed().saturating_sub(human_paused));
        let paused_before = human_wait.paused_elapsed();
        let _joined = super::nested_startup::join(&human_wait);
        human_wait
            .deadline(remaining)
            .map_err(|_| E::TimedOut)?
            .timeout(async {
                if let Some((incarnation, attempt)) = attempt {
                    attempted = true;
                    connect_attempt(registry, location, incarnation, attempt, false).await;
                } else {
                    notified.await;
                }
            })
            .await
            .map_err(|_| E::TimedOut)?;
        human_paused =
            human_paused.saturating_add(human_wait.paused_elapsed().saturating_sub(paused_before));
    }
}
