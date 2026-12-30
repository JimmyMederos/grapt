//! Bounded channels and task ownership for a physical attempt.
use super::nested;
use super::task_drivers::{cancelled_tool_outcome, pump_reader};
use super::{
    AttemptCancelCause, NestedTools, OwnedTask, ProviderReader, SharedDiagnostics, ToolMessage,
    ToolRunner,
};
use crate::budgets::{BoundedToolInput, ATTEMPT_TOOL_BUDGET, TOOL_CHANNEL_CAPACITY};
use crate::residency::Residency;
use grapt_provider::{AttemptFragment, ToolExecution};
use grapt_types::{InterruptionSource, PhysicalAttemptId, ToolCallId};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::JoinSet;

/// Scoped tasks, channels and permits for one physical attempt.
pub(super) struct AttemptIo<T> {
    pub(super) tools: Arc<T>,
    order: ResponseOrder,
    permits: Arc<Semaphore>,
    compositions: Arc<Semaphore>,
    nested_tx: mpsc::Sender<nested::NestedRequest>,
    pub(super) nested_rx: mpsc::Receiver<nested::NestedRequest>,
    pub(super) fragment_rx: mpsc::Receiver<AttemptFragment>,
    tool_tx: mpsc::Sender<ToolMessage>,
    pub(super) tool_rx: mpsc::Receiver<ToolMessage>,
    pub(super) cancel_tx: watch::Sender<Option<AttemptCancelCause>>,
    pub(super) cancel_rx: watch::Receiver<Option<AttemptCancelCause>>,
    residency: Residency,
    pub(super) step: watch::Receiver<Option<InterruptionSource>>,
    pub(super) shared: Arc<SharedDiagnostics>,
    pub(super) tasks: JoinSet<()>,
}

impl<T: ToolRunner> AttemptIo<T> {
    pub(super) fn new(
        tools: Arc<T>,
        cancel_tx: watch::Sender<Option<AttemptCancelCause>>,
        cancel_rx: watch::Receiver<Option<AttemptCancelCause>>,
        residency: Residency,
        step: watch::Receiver<Option<InterruptionSource>>,
        fragment_rx: mpsc::Receiver<AttemptFragment>,
    ) -> Self {
        let (tool_tx, tool_rx) = mpsc::channel(TOOL_CHANNEL_CAPACITY);
        let (nested_tx, nested_rx) = mpsc::channel(nested::NESTED_CHANNEL_CAPACITY);
        Self {
            tools,
            order: ResponseOrder::default(),
            permits: Arc::new(Semaphore::new(ATTEMPT_TOOL_BUDGET)),
            compositions: Arc::new(Semaphore::new(nested::COMPOSITION_LIMIT)),
            nested_tx,
            nested_rx,
            fragment_rx,
            tool_tx,
            tool_rx,
            cancel_tx,
            cancel_rx,
            residency,
            step,
            shared: Arc::new(SharedDiagnostics::default()),
            tasks: JoinSet::new(),
        }
    }

    pub(super) fn spawn_reader<F, R>(
        &self,
        make_reader: F,
        fragment_tx: mpsc::Sender<AttemptFragment>,
    ) -> OwnedTask
    where
        F: FnOnce() -> R + Send + 'static,
        R: ProviderReader,
    {
        // The stream opens here and only here: one factory call, after the
        // attempt-start fact is durable.
        //
        // Two things bound this task's life, and both are needed. `OwnedTask`
        // ABORTS it when this frame unwinds — see its own documentation. The
        // self.residency token it carries is what lets the coordinator observe the abort
        // having been HONOURED: the token dies with the task's future, which is the
        // only moment at which a replacement drain may open a reader of its own.
        let reader_residency = self.residency.clone();
        let reader_cancel = self.cancel_rx.clone();
        let reader_step = self.step.clone();
        let reader_shared = Arc::clone(&self.shared);
        OwnedTask(tokio::spawn(async move {
            let _residency = reader_residency;
            pump_reader(
                make_reader(),
                fragment_tx,
                reader_cancel,
                reader_step,
                reader_shared,
            )
            .await;
        }))
    }

    pub(super) fn nested_tools(
        &self,
        call: &ToolCallId,
        attempt: &PhysicalAttemptId,
    ) -> NestedTools {
        NestedTools::new(
            call.clone(),
            attempt.clone(),
            self.tools.clone(),
            self.nested_tx.clone(),
            Arc::clone(&self.permits),
            Arc::clone(&self.compositions),
        )
    }

    /// Argument streams can interleave. Reserve the position when the name
    /// arrives, even if a later call finishes its arguments first.
    pub(super) fn observe_input(&mut self, fragment: &AttemptFragment) {
        if let AttemptFragment::ToolInputOpened {
            call,
            tool,
            execution: ToolExecution::Local,
            ..
        } = fragment
        {
            let dependencies = self.order.register(self.tools.file_access(tool));
            self.order.open.insert(call.clone(), dependencies);
        } else if let AttemptFragment::ToolInputInvalid { call, .. } = fragment {
            self.order.open.remove(call);
        }
    }

    pub(super) fn finish_inputs(&mut self) {
        self.order.open.clear();
    }

    pub(super) fn spawn_local(
        &mut self,
        attempt: &PhysicalAttemptId,
        tool: LocalTool,
        nested: Option<NestedTools>,
    ) {
        let dependencies = self
            .order
            .open
            .remove(&tool.call)
            .unwrap_or_else(|| self.order.register(self.tools.file_access(&tool.name)));
        let LocalTool {
            call,
            name: tool,
            input,
        } = tool;
        let tools = Arc::clone(&self.tools);
        let permits = Arc::clone(&self.permits);
        let shared = Arc::clone(&self.shared);
        let tool_tx = self.tool_tx.clone();
        let mut cancel = self.cancel_rx.clone();
        let residency = self.residency.clone();
        let attempt = Some(attempt.clone());
        self.tasks.spawn(async move {
            // Held for the task's whole life. A `JoinSet` aborts its tasks on drop,
            // but an abort is a request; this token is what proves it landed.
            let _residency = residency;
            // A waiter must never consume a permit its predecessor could need.
            let _completion = tokio::select! {
                biased;
                _ = cancel.wait_for(Option::is_some) => return,
                completion = dependencies.ready() => completion,
            };
            // The budget bounds concurrency. The 17th tool waits here.
            let admission = nested.as_ref().map(NestedTools::composition_permits)
                .unwrap_or_else(|| Arc::clone(&permits));
            if admission.available_permits() == 0 {
                shared.tool_permit_waits.fetch_add(1, Ordering::Relaxed);
            }
            let permit = tokio::select! {
                biased;
                _ = cancel.wait_for(Option::is_some) => return,
                permit = admission.acquire() => permit,
            };
            let Ok(_permit) = permit else { return };

            let running = shared.tools_running.fetch_add(1, Ordering::Relaxed) + 1;
            shared
                .tools_peak_concurrent
                .fetch_max(running, Ordering::Relaxed);

            let outcome = tokio::select! {
                biased;
                cause = cancel.wait_for(Option::is_some) => {
                    let by = match cause.ok().and_then(|value| *value) {
                        Some(AttemptCancelCause::Interrupted { by }) => by,
                        Some(AttemptCancelCause::NoProgress
                            | AttemptCancelCause::ProviderDeadline
                            | AttemptCancelCause::AttemptDeadline) | None => InterruptionSource::ManagedShutdown,
                    };
                    shared.tools_running.fetch_sub(1, Ordering::Relaxed);
                    let _ = tool_tx.try_send(ToolMessage::Terminal {
                        call,
                        outcome: cancelled_tool_outcome(by),
                    });
                    return;
                }
                outcome = tools.run_with_nested(attempt, call.clone(), tool, input, nested) => outcome,
            };
            shared.tools_running.fetch_sub(1, Ordering::Relaxed);
            let _ = tool_tx.send(ToolMessage::Terminal { call, outcome }).await;
        });
    }
}

pub(super) struct LocalTool {
    pub(super) call: ToolCallId,
    pub(super) name: String,
    pub(super) input: BoundedToolInput,
}

/// File dependencies of a direct provider call. Nested tools follow their
/// composition's own execution order and never join the parent's wait set.
#[derive(Debug)]
pub enum FileAccess {
    Mutation,
    Command,
    Inspection,
    Independent,
}

impl FileAccess {
    pub fn canonical(name: &str) -> Self {
        match name {
            "edit" | "write" | "patch" | "apply_patch" | "edit_notebook" => Self::Mutation,
            "shell" | "exec_command" | "write_stdin" => Self::Command,
            "read" | "read_lines" | "glob" | "grep" | "list" | "view_image" => Self::Inspection,
            _ => Self::Independent,
        }
    }
}

/// Snapshot only earlier calls in provider order, before task scheduling
/// can reorder them. Both lists are bounded by ATTEMPT_TOOL_CALL_LIMIT.
#[derive(Default)]
struct ResponseOrder {
    open: BTreeMap<ToolCallId, Dependencies>,
    mutations: Vec<watch::Receiver<()>>,
    commands: Vec<watch::Receiver<()>>,
}

impl ResponseOrder {
    fn register(&mut self, access: FileAccess) -> Dependencies {
        let (prior, notify) = match access {
            FileAccess::Mutation => (&self.commands, Some(&mut self.mutations)),
            FileAccess::Command => (&self.mutations, Some(&mut self.commands)),
            FileAccess::Inspection => (&self.mutations, None),
            FileAccess::Independent => return Dependencies::default(),
        };
        let completion = notify.map(|list| {
            let (sender, receiver) = watch::channel(());
            list.push(receiver);
            sender
        });
        Dependencies {
            prior: prior.clone(),
            completion,
        }
    }
}

#[derive(Default)]
struct Dependencies {
    prior: Vec<watch::Receiver<()>>,
    completion: Option<watch::Sender<()>>,
}

impl Dependencies {
    /// The task owns the sole sender until it returns or is dropped, including
    /// cancellation while waiting for an earlier call or a concurrency permit.
    async fn ready(self) -> Option<watch::Sender<()>> {
        for mut earlier in self.prior {
            let _closed = earlier.changed().await;
        }
        self.completion
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::Poll;

    #[tokio::test]
    async fn waits_for_every_predecessor_and_releases_on_drop() {
        let mut order = ResponseOrder::default();
        let first = order.register(FileAccess::canonical("write"));
        let second = order.register(FileAccess::canonical("apply_patch"));
        let command = order.register(FileAccess::canonical("exec_command"));
        let subsequent = order.register(FileAccess::canonical("patch"));
        let mut waiting = std::pin::pin!(command.ready());
        drop(second.ready().await);
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await,
            Poll::Pending
        ));
        // Dropping the first call before it even starts still releases the command.
        drop(first);
        let running = waiting.await;
        let mut edit = std::pin::pin!(subsequent.ready());
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(edit.as_mut().poll(cx))).await,
            Poll::Pending
        ));
        drop(running);
        assert!(edit.await.is_some());
    }
}
