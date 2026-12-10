//! The close-grace deadline: when a Session's last window has been gone for
//! its grace, the driver stops the turn.
use grapt_api::wire::STALL_TICK;
use grapt_types::SessionId;
use std::sync::Arc;

/// Stops a turn whose last window is gone.
pub(crate) type CloseStop =
    Arc<dyn Fn(SessionId) -> grapt_runtime::BoxFuture<'static, ()> + Send + Sync>;

/// The product's end of the window registry: where the deadline comes from, and
/// what stopping an unwatched turn means here.
pub(super) struct CloseGraceDrive {
    windows: Arc<grapt_api::WindowWatch>,
    stop: CloseStop,
}

impl CloseGraceDrive {
    pub(super) fn new(windows: Arc<grapt_api::WindowWatch>, stop: CloseStop) -> Self {
        Self { windows, stop }
    }

    /// Wakes whenever a window attaches or leaves.
    pub(super) fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.windows.changes()
    }

    /// Sleep until a grace expires and return the Sessions it names.
    ///
    /// Cancelled by any other branch of the driver's loop, and safe to cancel:
    /// expired graces are taken only when they are returned, and the caller
    /// stops them with [`Self::stop`] outside the race, so a stop is never cut
    /// off between its interrupt and its hold. It sleeps to the earlier of the
    /// next deadline and [`STALL_TICK`], or until a window changes.
    ///
    /// Every reading is monotonic. A wake is late only when it lands after the
    /// tick it was due, which means the loop itself was blocked across that
    /// tick: that time was the stall's, not the window's absence, so the
    /// running graces restart rather than expire. An ordinary wake, including
    /// the one at a grace deadline, is never late and decides nothing extra.
    pub(super) async fn expired(
        &self,
        changes: &mut tokio::sync::watch::Receiver<()>,
    ) -> Vec<SessionId> {
        let mut tick_was_due = tokio::time::Instant::now();
        loop {
            let now = tokio::time::Instant::now();
            if now.saturating_duration_since(tick_was_due) > STALL_TICK {
                self.windows.rebase(now);
            }
            let expired = self.windows.expired(now);
            if !expired.is_empty() {
                return expired;
            }
            tick_was_due = now + STALL_TICK;
            let stall = tokio::time::sleep_until(tick_was_due);
            tokio::pin!(stall);
            match self.windows.next_deadline(now) {
                None => {
                    // Nothing is unwatched, so there is nothing to time out. Sleep
                    // until a window changes; a closed receiver means the hub is
                    // gone, and there is nothing left to stop. The stall tick still
                    // runs, so a loop that was blocked is noticed when it recovers.
                    tokio::select! {
                        _ = &mut stall => {}
                        changed = changes.changed() => {
                            if changed.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    }
                }
                Some(deadline) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => {}
                        _ = &mut stall => {}
                        changed = changes.changed() => {
                            if changed.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Stop each expired Session in turn. Stopping blocks the loop like any
    /// stall, so the same late-tick rule applies: if it held the loop past
    /// the tick, the running graces restart rather than expire.
    pub(super) async fn stop(&self, expired: Vec<SessionId>) {
        let tick_was_due = tokio::time::Instant::now() + STALL_TICK;
        for session in expired {
            (self.stop)(session).await;
        }
        let now = tokio::time::Instant::now();
        if now.saturating_duration_since(tick_was_due) > STALL_TICK {
            self.windows.rebase(now);
        }
    }
}
