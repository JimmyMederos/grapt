//! How long one background request may take, whatever carries it.
//!
//! Most requests have a fixed allowance. An observed startup form (an MCP
//! inspect or list) spends an ACTIVE allowance instead, whose clock pauses
//! while a human is asked and charges a longer human allowance meanwhile.
//! Every connection's background lanes choose and spend allowances here, so
//! a socket and an in-process host give up on a request at the same moment.
use std::time::Duration;

use crate::contract::{CatalogOperation, McpOperation, Operation};
use crate::outgoing;
use crate::transport::TransportError;

/// How long a human may take to answer a startup form.
const HUMAN_ALLOWANCE: Duration = Duration::from_secs(600);

/// An operator request with no allowance of its own.
const OPERATOR_ALLOWANCE: Duration = Duration::from_secs(80);

/// What a lane's request is allowed: a fixed time, or the connection's
/// active startup allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Limit {
    Within(Duration),
    Startup,
}

/// A history, recovery or tool read.
pub(crate) fn read(operation: Operation) -> Limit {
    Limit::Within(outgoing::allowance(operation))
}

/// A catalog read; inspecting a command may present a startup form.
pub(crate) fn catalog(operation: Operation) -> Limit {
    if operation == Operation::Catalog(CatalogOperation::CommandInspect) {
        Limit::Startup
    } else {
        read(operation)
    }
}

/// An operator request. Only observed startup forms spend the shared human
/// allowance; ordinary acquisition still has its own fixed time.
pub(crate) fn operator(operation: Operation) -> Limit {
    match operation {
        Operation::Mcp(McpOperation::List) | Operation::Mcp(McpOperation::Inspect) => {
            Limit::Startup
        }
        Operation::Catalog(CatalogOperation::ClaudePlugin) => {
            Limit::Within(grapt_api::wire::CLAUDE_PLUGIN_ALLOWANCE)
        }
        _ => Limit::Within(OPERATOR_ALLOWANCE),
    }
}

/// The failure a request that outlived its allowance is reported as.
pub(crate) fn elapsed() -> TransportError {
    TransportError::Unavailable {
        reason: "response acquisition allowance elapsed".into(),
    }
}

/// One request's clock.
#[derive(Debug)]
pub(crate) struct Allowance {
    /// `None` for an allowance too long to add: it never expires.
    deadline: Option<tokio::time::Instant>,
    startup: Option<StartupClock>,
}

impl Allowance {
    pub(crate) fn within(allowance: Duration) -> Self {
        Self {
            deadline: tokio::time::Instant::now().checked_add(allowance),
            startup: None,
        }
    }

    /// `limit`, with `startup_active` as the active startup allowance.
    pub(crate) fn of(limit: Limit, startup_active: Duration) -> Self {
        match limit {
            Limit::Within(allowance) => Self::within(allowance),
            Limit::Startup => Self {
                deadline: None,
                startup: Some(StartupClock {
                    observed_at: tokio::time::Instant::now(),
                    active_left: startup_active,
                    human_left: HUMAN_ALLOWANCE,
                    human_wait: false,
                }),
            },
        }
    }

    /// A human is, or no longer is, being asked. Charges the time since the
    /// last observation first, so toggling never renews either allowance.
    pub(crate) fn human_wait(&mut self, waiting: bool) {
        if let Some(clock) = &mut self.startup {
            clock.account();
            clock.human_wait = waiting;
        }
    }

    pub(crate) fn expired(&mut self) -> bool {
        match &mut self.startup {
            Some(clock) => {
                clock.account();
                clock.active_left.is_zero() || clock.human_left.is_zero()
            }
            None => self
                .deadline
                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline),
        }
    }
}

/// One startup acquisition owns both allowances across every observed form.
#[derive(Debug)]
struct StartupClock {
    observed_at: tokio::time::Instant,
    active_left: Duration,
    human_left: Duration,
    human_wait: bool,
}

impl StartupClock {
    fn account(&mut self) {
        let now = tokio::time::Instant::now();
        let elapsed = now.saturating_duration_since(self.observed_at);
        self.observed_at = now;
        let remaining = if self.human_wait {
            &mut self.human_left
        } else {
            &mut self.active_left
        };
        *remaining = remaining.saturating_sub(elapsed);
    }
}
