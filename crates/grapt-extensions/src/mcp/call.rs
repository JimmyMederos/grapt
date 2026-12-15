//! Admission, fencing and retirement of one configured MCP tool call.
use super::{
    channel, describe_launch, run_call_with, ConnectionCall, LaunchIdentity, McpCallRefusal,
    McpRegistry, ServerEntry, MAX_QUEUED_CALLERS,
};
use grapt_mcp::{session::Unusable, McpToolName, ToolCallOutcome};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

const MAX_CONNECTION_BINDS: usize = 2;

/// A private exchange abandoned mid-frame cannot lend its channel to the next
/// call: the unconsumed reply still belongs to the abandoned request.
struct PrivateExchange<'a, T> {
    held: &'a super::HeldIo<T>,
    completed: bool,
}
impl<T> Drop for PrivateExchange<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            self.held.observe(Unusable::Failed(
                "private MCP exchange interrupted".to_owned(),
            ));
            self.held.retire();
        }
    }
}

impl McpRegistry {
    /// Run one discovered tool on one connected server, under this call's own
    /// lease.
    ///
    /// The lease is what makes the hard cases decidable rather than hopeful.
    /// `begin_call` refuses a tool this connection never discovered, a call id
    /// already in flight, a call id that already reached a terminal, and a load
    /// above the declared bound — before a byte is written. `settle` refuses a
    /// lease minted under a retired generation. A grant binds the declaration;
    /// each actual dispatch still uses a fresh lease on its current connection.
    ///
    /// The connection is addressed by LOCATION and NAME together, and the tool
    /// by the name this connection actually published. A call cannot be
    /// redirected to a same-named server in another project.
    #[cfg(test)]
    pub(crate) async fn call(
        &self,
        target: CallTarget<'_>,
        call_id: &str,
        arguments: Value,
        deadline: Duration,
    ) -> Result<ToolCallOutcome, McpCallRefusal> {
        let call = ToolCall {
            target,
            call_id,
            arguments,
            deadline,
            attempt: None,
            metadata: None,
        };
        self.call_with(call, None).await
    }

    pub async fn call_with(
        &self,
        call: ToolCall<'_>,
        mut handler: Option<&mut dyn channel::ServerRequestHandler>,
    ) -> Result<ToolCallOutcome, McpCallRefusal> {
        let ToolCall {
            target,
            call_id,
            mut arguments,
            deadline,
            attempt,
            metadata,
        } = call;
        // The registry lock is held ONLY to find the connection and clone its
        // I/O handle. It is released before any network work, so a silent
        // server cannot block another location's status read or an unrelated
        // dispatch.
        // THE BUDGET COVERS THE WHOLE ADMISSION. The clock starts before the
        // registry lock, not after it: a caller queued behind a status refresh
        // was previously charged nothing for that wait and could outlive the
        // deadline it was given before its own work began.
        let mut admitted = tokio::time::Instant::now();
        let bound_producer = binds_producer(target.server, metadata.as_ref());
        let retry_read =
            bound_producer && super::producer_version::replayable_read(target.tool, &arguments);
        let mut retry_send = false;
        let mut replayed = false;
        for binding in 0..MAX_CONNECTION_BINDS {
            if binding > 0 {
                let human_paused = super::admission::recover_queued(
                    self,
                    target.location,
                    target.server,
                    target.approved,
                    deadline.saturating_sub(admitted.elapsed()),
                )
                .await?;
                charge_human_pause(&mut admitted, human_paused)?;
            }
            let bound = bind(
                self,
                &target,
                binding,
                deadline.saturating_sub(admitted.elapsed()),
            )
            .await?;
            if bound_producer && binding == 0 && bound.accepts_send_key {
                retry_send = super::producer_version::prepare_send(
                    &mut arguments,
                    target.location,
                    call_id,
                    attempt,
                );
            } else if retry_send && !bound.accepts_send_key {
                // A replacement that no longer advertises the contract cannot
                // receive an uncertain write, even with its original key.
                return Err(McpCallRefusal::ProducerVersionChanged { recovered: true });
            }
            if let (Some(metadata), Some(capture)) = (&metadata, &bound.stderr) {
                protect_private_values(capture, &arguments, metadata);
            }
            let budget = Budget { deadline, admitted };
            let request = CallRequest {
                target: &target,
                call_id,
                attempt,
                metadata: metadata.as_ref(),
            };
            let consumer = handler
                .as_mut()
                .map(|consumer| &mut **consumer as &mut dyn channel::ServerRequestHandler);
            let exchanged =
                exchange(self, bound.held, &request, &arguments, consumer, budget).await?;
            match exchanged {
                Exchange::Rebind => continue,
                Exchange::Finished(outcome) => return outcome,
                Exchange::ProducerRefused => {
                    self.changed.notify_waiters();
                    let retryable = retry_read || retry_send;
                    let replay = retryable && binding + 1 < MAX_CONNECTION_BINDS;
                    let recovered = if retryable && !replay {
                        false
                    } else {
                        match super::admission::recover_queued(
                            self,
                            target.location,
                            target.server,
                            target.approved,
                            deadline.saturating_sub(admitted.elapsed()),
                        )
                        .await
                        {
                            Ok(human_paused) => {
                                charge_human_pause(&mut admitted, human_paused)?;
                                true
                            }
                            Err(_) => false,
                        }
                    };
                    if replay && recovered {
                        replayed = true;
                        continue;
                    }
                    return Err(producer_refusal(replayed, retry_send, recovered));
                }
            }
        }
        Err(retired_while_queued(target.approved))
    }
}

/// Queue for one bound connection and run the call on it, all inside the
/// call's budget. A producer refusal retires the connection and releases
/// every hold on it before returning.
async fn exchange(
    registry: &McpRegistry,
    held: Arc<super::HeldIo<super::LiveIo>>,
    request: &CallRequest<'_>,
    arguments: &Value,
    handler: Option<&mut dyn channel::ServerRequestHandler>,
    budget: Budget,
) -> Result<Exchange, McpCallRefusal> {
    // WAITING IS INSIDE THE BUDGET. One caller at a time per connection is
    // a real constraint — the channel is a single correlated stream — but
    // a caller queued behind another call must not wait past its own
    // deadline and then still start. The lock wait is covered by the same
    // deadline as the exchange, so a caller times out rather than
    // silently outliving the budget it was given.
    // ADMITTED TO THE QUEUE, or refused. A deadline bounds how LONG one
    // caller waits, not how MANY do, and each waiter holds a reference
    // that keeps the child alive past any eviction. The ticket is released
    // however this caller leaves, including by timing out.
    let Some(_ticket) = held.enqueue(MAX_QUEUED_CALLERS) else {
        return Err(McpCallRefusal::Busy {
            waiting: MAX_QUEUED_CALLERS,
        });
    };
    let mut guard = tokio::select! {
        biased;
        () = held.retired() => return Ok(Exchange::Rebind),
        acquired = tokio::time::timeout(budget.remaining(), held.io().lock()) => acquired,
    }
    .map_err(|_| McpCallRefusal::TimedOut)?;
    // Nothing was written while queued. Resolve the current connection
    // again if this one retired, under the original deadline and grant.
    if held.is_retired() {
        return Ok(Exchange::Rebind);
    }
    let remaining = budget.remaining();
    let io = &mut *guard;
    let mut private_exchange = request.metadata.map(|_| PrivateExchange {
        held: held.as_ref(),
        completed: false,
    });
    let mut channel_reusable = false;
    // Only bound StateEngine reads and a send keyed before its first
    // attempt may replay, and only after an explicit producer refusal.
    let outcome = tokio::select! {
        biased;
        () = held.retired() => Err(McpCallRefusal::ConnectionReplaced {
            approved: describe_launch(request.target.approved), current: "connection retired during the call".into(),
        }),
        outcome = run_call_with(
        &mut io.channel,
        &mut io.session,
        registry.bounds,
        ConnectionCall {
            tool: request.target.tool,
            call_id: request.call_id,
            arguments: arguments.clone(),
            deadline: remaining,
            attempt: request.attempt,
            metadata: request.metadata.cloned(),
        },
        handler,
        &mut channel_reusable,
        ) => outcome,
    };
    // Validation of an already consumed result cannot poison its channel.
    if channel_reusable {
        if let Some(exchange) = &mut private_exchange {
            exchange.completed = true;
        }
    }
    // A hangup this call SAW is knowledge the next status read needs. It is
    // published without waiting on anything, so a list can report the
    // present rather than repeating that startup once succeeded.
    if let Err(McpCallRefusal::Disconnected(_)) = &outcome {
        held.observe(Unusable::Disconnected);
    }
    if !(request.bound_producer() && super::producer_version::refused(&outcome)) {
        return Ok(Exchange::Finished(outcome));
    }
    // A refusal cannot prove that a write had no effect. A keyed
    // send instead relies on the server's advertised deduplication.
    // Unsent callers retain ordinary bounded queued recovery.
    held.observe(Unusable::Disconnected);
    held.retire();
    if let Some(exchange) = &mut private_exchange {
        exchange.completed = true;
    }
    drop(private_exchange);
    drop(guard);
    drop(_ticket);
    drop(held);
    Ok(Exchange::ProducerRefused)
}

/// Resolve the current connection for one binding and clone its I/O
/// handle. The registry lock is held only for this lookup, under the
/// call's remaining budget.
async fn bind(
    registry: &McpRegistry,
    target: &CallTarget<'_>,
    binding: usize,
    remaining: Duration,
) -> Result<Bound, McpCallRefusal> {
    let CallTarget {
        location,
        server,
        tool,
        approved,
    } = *target;
    let Ok(mut locations) = tokio::time::timeout(remaining, registry.entries.lock()).await else {
        return Err(McpCallRefusal::TimedOut);
    };
    // A MISSING LOCATION AND A MISSING SERVER ARE DIFFERENT FAULTS.
    // Reporting both as `NoSuchServer` sent a location-keying defect
    // to be investigated as a publication one.
    let held = locations.get_mut(location).ok_or_else(|| {
        if binding == 0 {
            McpCallRefusal::NoSuchLocation(location.to_owned())
        } else {
            retired_while_queued(approved)
        }
    })?;
    let entry = held.entries.get_mut(server).ok_or_else(|| {
        if binding == 0 {
            McpCallRefusal::NoSuchServer(server.to_owned())
        } else {
            retired_while_queued(approved)
        }
    })?;
    let live = match entry {
        ServerEntry::Live(live) => live,
        ServerEntry::Disabled => return Err(McpCallRefusal::NotConnected(Unusable::Disabled)),
        ServerEntry::Unusable(reason, _, _) => {
            return Err(McpCallRefusal::NotConnected(reason.clone()))
        }
    };

    // Reconnection alone keeps the grant. Configuration and the
    // resolved launch must still match before taking any I/O handle.
    if !live.launch().matches_approval(approved) {
        return Err(McpCallRefusal::ConnectionReplaced {
            approved: describe_launch(approved),
            current: describe_launch(live.launch()),
        });
    }
    Ok(Bound {
        held: Arc::clone(&live.io),
        stderr: live.stderr.clone(),
        accepts_send_key: super::producer_version::accepts_send_key(tool, live.catalog()),
    })
}

/// Where one call is addressed: a server by location and name, and the tool
/// that connection published, under the approved launch.
#[derive(Clone, Copy)]
pub struct CallTarget<'a> {
    pub location: &'a str,
    pub server: &'a str,
    pub tool: &'a McpToolName,
    pub approved: &'a LaunchIdentity,
}

impl std::fmt::Debug for CallTarget<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallTarget")
            .field("location", &self.location)
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

/// One tool call as its caller asks for it: where it goes, what it carries,
/// and the budget and physical attempt it runs under.
pub struct ToolCall<'a> {
    pub target: CallTarget<'a>,
    pub call_id: &'a str,
    pub arguments: Value,
    pub deadline: Duration,
    pub attempt: Option<&'a grapt_types::PhysicalAttemptId>,
    pub metadata: Option<Value>,
}

impl std::fmt::Debug for ToolCall<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCall")
            .field("target", &self.target)
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}

/// One call's identity: its target, call id, physical attempt and private
/// metadata.
struct CallRequest<'a> {
    target: &'a CallTarget<'a>,
    call_id: &'a str,
    attempt: Option<&'a grapt_types::PhysicalAttemptId>,
    metadata: Option<&'a Value>,
}

impl CallRequest<'_> {
    fn bound_producer(&self) -> bool {
        binds_producer(self.target.server, self.metadata)
    }
}

/// A StateEngine call carrying producer metadata is bound to the producer
/// contract.
fn binds_producer(server: &str, metadata: Option<&Value>) -> bool {
    server == "stateengine" && metadata.is_some()
}

/// The deadline of one call, measured from its admission.
#[derive(Clone, Copy)]
struct Budget {
    deadline: Duration,
    admitted: tokio::time::Instant,
}

impl Budget {
    fn remaining(self) -> Duration {
        self.deadline.saturating_sub(self.admitted.elapsed())
    }
}

/// How one exchange on a bound connection ended.
enum Exchange {
    /// The connection retired before anything was written: bind again.
    Rebind,
    /// The call reached its outcome on this connection.
    Finished(Result<ToolCallOutcome, McpCallRefusal>),
    /// The producer refused; the connection is retired and released.
    ProducerRefused,
}

/// The connection one binding resolved, cloned out from under the registry
/// lock.
struct Bound {
    held: Arc<super::HeldIo<super::LiveIo>>,
    stderr: Option<super::stderr::Capture>,
    accepts_send_key: bool,
}

/// Keep every string argument and metadata value of a private exchange out of
/// the server's captured stderr.
fn protect_private_values(capture: &super::stderr::Capture, arguments: &Value, metadata: &Value) {
    for value in arguments
        .as_object()
        .into_iter()
        .flat_map(|values| values.values())
        .chain(
            metadata
                .as_object()
                .into_iter()
                .flat_map(|values| values.values()),
        )
        .filter_map(Value::as_str)
    {
        capture.protect(value);
    }
}

/// Time a human spent answering a startup prompt is not charged to the call.
fn charge_human_pause(
    admitted: &mut tokio::time::Instant,
    human_paused: Duration,
) -> Result<(), McpCallRefusal> {
    *admitted = admitted
        .checked_add(human_paused)
        .ok_or(McpCallRefusal::TimedOut)?;
    Ok(())
}

/// The refusal reported once a producer refusal ends the call.
fn producer_refusal(replayed: bool, retry_send: bool, recovered: bool) -> McpCallRefusal {
    if replayed && retry_send {
        McpCallRefusal::ProducerWriteRetryRefused
    } else if replayed {
        McpCallRefusal::ProducerReadRetryRefused
    } else {
        McpCallRefusal::ProducerVersionChanged { recovered }
    }
}

fn retired_while_queued(approved: &LaunchIdentity) -> McpCallRefusal {
    McpCallRefusal::ConnectionReplaced {
        approved: describe_launch(approved),
        current: "a connection retired while this call was queued".to_owned(),
    }
}
