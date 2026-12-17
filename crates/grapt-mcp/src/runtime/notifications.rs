// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// bb64b894fd67158be0f874872e6d7bfe717e7368. Modified for bounded coalescing
// and the held channel's sole reader.
use super::catalog_events::Emitter;
use super::{subscriptions::HeldIo, Declaration, LiveIo, McpRegistry, ServerEntry};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Weak,
    },
    task::Poll,
    time::Duration,
};

const TOOLS_CHANGED: u8 = 4;
const LISTING: u8 = 8;

#[derive(Debug)]
pub(crate) struct Signal {
    bits: AtomicU8,
    tools: bool,
    resources: Arc<super::subscriptions::State>,
    emitter: Arc<Emitter>,
    location: String,
}
impl Signal {
    pub(crate) fn changed(&self) {
        self.emitter.resource_changed(&self.location);
    }
    pub(crate) fn accept(&self, notification: &serde_json::Value) {
        if notification["method"] == "notifications/resources/updated" {
            if self.resources.notify(notification) {
                self.changed();
            }
            return;
        }
        let bit = match notification["method"].as_str() {
            Some("notifications/prompts/list_changed") => 1,
            Some("notifications/resources/list_changed") => 2,
            Some("notifications/tools/list_changed") if self.tools => TOOLS_CHANGED,
            _ => return,
        };
        if self.bits.fetch_or(bit, Ordering::AcqRel) & bit == 0 {
            self.emitter.emit(&self.location);
        }
    }
    pub(crate) fn clear(&self, kind: crate::content::CatalogKind) {
        let bit = if kind == crate::content::CatalogKind::Prompts {
            1
        } else {
            2
        };
        self.bits.fetch_and(!bit, Ordering::AcqRel);
    }
}
#[derive(Debug)]
pub(crate) struct Intake {
    reader: tokio::task::JoinHandle<()>,
    signal: Arc<Signal>,
}

impl super::LiveServer {
    pub(crate) fn tools_pending(&self) -> bool {
        self.notifications.as_ref().is_some_and(|intake| {
            intake.signal.bits.load(Ordering::Acquire) & (TOOLS_CHANGED | LISTING) != 0
        })
    }
}

impl Drop for Intake {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
impl McpRegistry {
    pub(crate) async fn connect(
        &self,
        key: &str,
        directory: &str,
        server: &str,
        declaration: &Declaration,
        startup: Arc<super::startup_lease::StartupLease>,
    ) -> ServerEntry {
        let roots = self.roots_for(key, server, declaration).await;
        let mut entry = self
            .connect_raw(directory, server, declaration, startup, roots)
            .await;
        if let ServerEntry::Live(live) = &entry {
            self.track_resources(&live.io.resources);
        }
        if let (Some(emitter), ServerEntry::Live(live)) = (&self.catalog_emitter, &mut entry) {
            live.io.resources.hint(emitter, key);
            let signal = Arc::new(Signal {
                bits: AtomicU8::new(0),
                tools: live.identity().advertises_tools(),
                resources: live.io.resources.clone(),
                emitter: emitter.clone(),
                location: key.into(),
            });
            live.io
                .io()
                .lock()
                .await
                .channel
                .set_catalog_signal(signal.clone());
            let weak = Arc::downgrade(&live.io);
            live.notifications = Some(Intake {
                reader: tokio::spawn(intake(weak)),
                signal,
            });
            emitter.emit(key);
        }
        entry
    }
}
async fn intake(weak: Weak<HeldIo<LiveIo>>) {
    loop {
        // Passive reads release their strong reference before sleeping. Cleanup
        // exchanges hold the same I/O lock, with a two-second ceiling and an
        // immediate retirement fence; there is still exactly one wire reader.
        let Some(held) = weak.upgrade() else {
            return;
        };
        if held.is_retired() || held.observed_unusable().is_some() {
            held.resources.close();
            return;
        }
        if let Ok(mut io) = held.io().try_lock() {
            match super::subscriptions::drain_one(&held, &mut io).await {
                Ok(()) | Err(super::ChannelError::CredentialStorageUnavailable) => {}
                Err(error) => {
                    held.observe_terminal(error.into_unusable());
                    held.retire();
                    return;
                }
            }
            let result = std::future::poll_fn(|cx| Poll::Ready(io.channel.poll_idle(cx))).await;
            if let Err(error) = result {
                held.observe_terminal(error.into_unusable());
                held.retire();
                return;
            }
        }
        drop(held);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

impl crate::host::CatalogNotifications for Signal {
    fn accept(&self, notification: &serde_json::Value) {
        Signal::accept(self, notification);
    }
    fn clear(&self, kind: crate::content::CatalogKind) {
        Signal::clear(self, kind);
    }
    fn changed(&self) {
        Signal::changed(self);
    }
}

impl McpRegistry {
    /// Each dirty server gets at most one bounded list exchange per snapshot.
    /// Keep the existing transport, approvals, subscriptions and call ledger.
    pub(crate) async fn refresh_changed_tools(&self, key: &str, incarnation: u64) {
        let changed: Vec<_> = {
            let locations = self.entries.lock().await;
            let Some(held) = locations
                .get(key)
                .filter(|held| held.incarnation == incarnation)
            else {
                return;
            };
            held.entries
                .iter()
                .filter_map(|(name, entry)| {
                    let ServerEntry::Live(live) = entry else {
                        return None;
                    };
                    let intake = live.notifications.as_ref()?;
                    (live.tools_pending() && live.observed_unusable().is_none()).then(|| {
                        (
                            name.clone(),
                            live.io.clone(),
                            intake.signal.clone(),
                            live.timeouts.catalog,
                        )
                    })
                })
                .collect()
        };
        let end = tokio::time::Instant::now() + super::retry::ROUND_BUDGET;
        for (name, held, signal, budget) in changed {
            let Some(_ticket) = held.enqueue(super::MAX_QUEUED_CALLERS) else {
                continue;
            };
            let deadline = end.min(tokio::time::Instant::now() + budget);
            let Ok(mut io) = tokio::time::timeout_at(deadline, held.io().lock()).await else {
                continue;
            };
            if held.is_retired()
                || tokio::time::Instant::now() >= deadline
                || signal.bits.load(Ordering::Acquire) & TOOLS_CHANGED == 0
            {
                continue;
            }
            // The sole reader holds the wire lock. A notification arriving
            // during pagination sets the dirty bit again for the next turn.
            signal.bits.fetch_or(LISTING, Ordering::AcqRel);
            signal.bits.fetch_and(!TOOLS_CHANGED, Ordering::AcqRel);
            let mut refresh = RefreshGuard(Some(&held));
            let result = tokio::select! {
                () = held.retired() => continue,
                result = list_tools(&mut io, self.bounds, deadline) => result,
            };
            let catalog = match result {
                Ok(catalog) => catalog,
                Err(error) => {
                    held.observe_terminal(error.into_unusable());
                    continue;
                }
            };
            let mut locations = self.entries.lock().await;
            let Some(ServerEntry::Live(live)) = locations
                .get_mut(key)
                .and_then(|location| location.entries.get_mut(&name))
            else {
                continue;
            };
            if !Arc::ptr_eq(&held, &live.io) || held.is_retired() {
                continue;
            }
            // No call can be in flight under this lock. Advance the session
            // generation so dispatch checks the very same names we publish.
            let names = catalog.iter().map(|tool| tool.name().clone()).collect();
            io.session.unusable(crate::session::Unusable::Failed(
                "tool catalog changed".into(),
            ));
            if io
                .session
                .start()
                .and_then(|_| io.session.ready(names))
                .is_err()
            {
                continue;
            }
            live.catalog = catalog;
            signal.bits.fetch_and(!LISTING, Ordering::Release);
            refresh.0 = None;
        }
    }
}

// A cancelled list exchange may have an unfinished frame. Never lend that
// channel (or its invalidated definitions) to the next call.
struct RefreshGuard<'a>(Option<&'a HeldIo<LiveIo>>);
impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        if let Some(held) = self.0 {
            held.retire();
        }
    }
}

async fn list_tools(
    io: &mut LiveIo,
    bounds: crate::McpBounds,
    deadline: tokio::time::Instant,
) -> Result<Vec<crate::DiscoveredTool>, super::ChannelError> {
    use super::ChannelError;
    let mut catalog = crate::discovery::ToolCatalog::new(bounds);
    loop {
        let request =
            crate::tools_list_page_request(io.channel.sequence(), bounds, catalog.cursor())
                .map_err(ChannelError::Protocol)?;
        let page = io
            .channel
            .exchange(
                request,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await?;
        if catalog.accept_page(&page).map_err(ChannelError::Protocol)? {
            return catalog.finish().map_err(ChannelError::Protocol);
        }
    }
}
