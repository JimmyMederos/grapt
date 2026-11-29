//! Bounded channels and task ownership for a physical attempt.
use super::nested;
use super::task_drivers::{pump_reader, spawn_tool};
use super::{
    AttemptCancelCause, NestedTools, OwnedTask, ProviderReader, SharedDiagnostics, ToolMessage,
    ToolRunner,
};
use crate::budgets::{BoundedToolInput, ATTEMPT_TOOL_BUDGET, TOOL_CHANNEL_CAPACITY};
use crate::residency::Residency;
use grapt_provider::AttemptFragment;
use grapt_types::{InterruptionSource, PhysicalAttemptId, ToolCallId};
use std::sync::Arc;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::JoinSet;

/// Scoped tasks, channels and permits for one physical attempt.
pub(super) struct AttemptIo<T> {
    pub(super) tools: Arc<T>,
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

    pub(super) fn spawn_local(
        &mut self,
        attempt: &PhysicalAttemptId,
        tool: LocalTool,
        nested: Option<NestedTools>,
    ) {
        spawn_tool(
            &mut self.tasks,
            Arc::clone(&self.tools),
            Arc::clone(&self.permits),
            Arc::clone(&self.shared),
            self.tool_tx.clone(),
            self.cancel_rx.clone(),
            tool.call,
            tool.name,
            tool.input,
            self.residency.clone(),
            Some(attempt.clone()),
            nested,
        );
    }
}

pub(super) struct LocalTool {
    pub(super) call: ToolCallId,
    pub(super) name: String,
    pub(super) input: BoundedToolInput,
}
