//! What the shown Session is: its roster and model, its title, whether it
//! runs and what it waits on, and how this window is connected to it. The
//! frame's chrome reads all of it, so every change moves the revision the
//! presenter repaints on.

use crate::ids::Agent;
use grapt_client::projection::feedback::Feedback;

pub struct Session {
    pub agents: Vec<Agent>,
    /// Whether the last session-list read could list anything.
    pub catalog: grapt_client::CatalogReach,
    pub session_pins: crate::sessions::Pins,
    pub model: Option<grapt_client::wire::ModelRow>,
    pub title: String,
    pub prompt_ready: bool,
    /// Whether the selected Session runs, once a backend update said.
    live_running: Option<bool>,
    /// No turn runs, but a command the last one left running does: its end
    /// starts the next turn, and a stop key ends it.
    pub waits_for_command: bool,
    /// The selected Session's running execution as last shown; a stop key
    /// aims at it so a late stop cannot reach the execution after it.
    pub live_execution: Option<grapt_client::wire::ExecutionWireId>,
    /// What to say once a checkpoint's rewind reopens its prompt; any other
    /// settlement drops it.
    pub checkpoint_next: Option<&'static str>,
    pub history: HistoryStatus,
    pub queued: grapt_client::wire::QueuedInputPreview,
    pub feedback: Option<Feedback>,
    pub failed_execution: Option<grapt_client::wire::ExecutionWireId>,
    /// The connection from the last backend update, for the heartbeat.
    pub link: crate::ids::Link,
    /// The footer's heartbeat, re-read every UI pass from the backend's own
    /// liveness and the connection; empty of any session activity.
    pub heartbeat: String,
    /// One neutral, self-clearing line for a live-event gap.
    pub gap_notice: crate::gap_notice::Notice,
}

#[derive(Default, PartialEq)]
pub struct HistoryStatus {
    /// The last published gap, used to age the notice between backend updates.
    pub stream_gap: bool,
    pub browsing: bool,
    /// The live conversation's newest reply, while an older page is shown.
    pub live_reply: Vec<grapt_client::SharedSlice>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            agents: Vec::new(),
            catalog: grapt_client::CatalogReach::Read,
            session_pins: Default::default(),
            model: None,
            title: "Grapt".into(),
            prompt_ready: false,
            live_running: None,
            waits_for_command: false,
            live_execution: None,
            checkpoint_next: None,
            history: HistoryStatus::default(),
            queued: Default::default(),
            feedback: None,
            failed_execution: None,
            link: Default::default(),
            heartbeat: String::new(),
            gap_notice: Default::default(),
        }
    }
}

impl Session {
    /// Record whether the selected Session runs. Returns whether a backend
    /// update had said so before, and whether this changes it.
    pub(super) fn observe_running(&mut self, running: bool) -> (bool, bool) {
        let initialized = self.live_running.is_some();
        let changed = self.live_running != Some(running);
        self.live_running = Some(running);
        (initialized, changed)
    }

    pub fn running(&self) -> bool {
        // Before the first backend snapshot, retain the existing session-row
        // presentation. Afterwards, the selected session may be outside that page.
        self.live_running.unwrap_or_else(|| {
            self.agents
                .iter()
                .any(|agent| agent.current && crate::subagents::running(&agent.status))
        })
    }

    /// Whether a stop key has something to stop.
    pub fn stoppable(&self) -> bool {
        self.running() || self.waits_for_command
    }

    /// The agent the composer speaks as: a viewed seat named by the title,
    /// else the current agent's display name.
    pub fn active_agent_name(&self) -> Option<String> {
        let current = self.agents.iter().find(|agent| agent.current);
        let seat = crate::ui::chrome::title(&self.title);
        seat.strip_suffix(" · seat")
            .or_else(|| current.and_then(|agent| agent.display_name.as_deref()))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| crate::transcript::markdown::literal(name).replace('\n', " "))
    }

    /// What the running turn is waiting on, from facts already installed.
    ///
    /// A provider-slot wait outranks compaction because the slot decision is
    /// what gates progress; both are reported while the turn is still running.
    pub fn phase(&self, compacting: bool) -> crate::activity::Phase {
        use crate::activity::Phase;
        if self.waits_for_command && !self.running() {
            return Phase::BackgroundCommand;
        }
        match self.feedback {
            Some(Feedback::WaitingForCapacity { .. }) => return Phase::WaitingForCapacity,
            Some(Feedback::WaitingForProviderSlot { .. }) => return Phase::WaitingForProvider,
            Some(Feedback::Retry { .. } | Feedback::Failed { .. } | Feedback::Interrupted)
            | None => {}
        }
        if compacting {
            return Phase::Compacting;
        }
        let in_child = self
            .agents
            .iter()
            .any(|agent| agent.current && agent.row.parent.is_some());
        if !in_child {
            let helpers = crate::subagents::running_helpers(&self.agents);
            if helpers > 0 {
                return Phase::WaitingForHelpers(helpers);
            }
        }
        Phase::Thinking
    }
}
