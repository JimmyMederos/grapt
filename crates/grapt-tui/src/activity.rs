// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// Execution-owned elapsed status.
//! Presentation timing is independent of provider token accounting.
use std::time::Duration;
use tokio::time::Instant;

/// Four-phase chevron fold cadence (light/deep pink swaps across `››`).
const PHASES: usize = 4;

/// What the seat is doing while it runs.
///
/// Elapsed time alone proves a turn is alive but not what it waits on, so a
/// provider wait, a compaction and ordinary generation all read the same. The
/// phase names the cause from facts the status line already holds.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Generation or tool work, with no phase-specific fact known.
    #[default]
    Thinking,
    /// The session compacts its context before continuing.
    Compacting,
    /// Admitted, but queued behind another run's provider slot.
    WaitingForProvider,
    /// Local preparation capacity is occupied; no provider attempt has opened.
    WaitingForCapacity,
    /// Lead session is waiting on active child helper sessions.
    WaitingForHelpers(usize),
    /// No turn runs: the session waits for a command it left running.
    BackgroundCommand,
}

#[derive(Default)]
pub struct Activity {
    started: Option<Instant>,
    seconds: u64,
    phase: usize,
    tokens: Option<usize>,
    state: Phase,
}

impl Activity {
    pub fn observe(
        &mut self,
        running: bool,
        tokens: Option<usize>,
        state: Phase,
        now: Instant,
    ) -> bool {
        if !running {
            let changed = self.started.take().is_some() || self.state != Phase::Thinking;
            self.seconds = 0;
            self.phase = 0;
            self.tokens = None;
            self.state = Phase::Thinking;
            return changed;
        }
        let changed = self.started.is_none() || self.tokens != tokens || self.state != state;
        if (self.state == Phase::BackgroundCommand) != (state == Phase::BackgroundCommand) {
            // The turn's time is not the wait's.
            self.started = None;
        }
        self.started.get_or_insert(now);
        self.tokens = tokens;
        self.state = state;
        self.tick(now) || changed
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        let elapsed = self
            .started
            .map_or(Duration::ZERO, |start| now.saturating_duration_since(start));
        let seconds = elapsed.as_secs();
        let phase = ((elapsed.as_millis() / 400) % PHASES as u128) as usize;
        let changed = seconds != self.seconds || phase != self.phase;
        self.seconds = seconds;
        self.phase = phase;
        changed
    }

    pub fn active(&self) -> bool {
        self.started.is_some()
    }

    pub fn phase(&self) -> usize {
        self.phase
    }

    pub fn label(&self) -> Option<String> {
        self.started?;
        // A known phase names its cause; output switches the generic generation
        // phase to visible work without inventing a second cause.
        let helpers_label;
        let state = match self.state {
            Phase::Compacting => "Compacting…",
            Phase::BackgroundCommand => "Background command running",
            Phase::WaitingForProvider => "Waiting for provider slot",
            Phase::WaitingForCapacity => "Waiting for capacity",
            Phase::WaitingForHelpers(1) => "Waiting for 1 helper",
            Phase::WaitingForHelpers(n) => {
                helpers_label = format!("Waiting for {n} helpers");
                helpers_label.as_str()
            }
            Phase::Thinking if self.tokens.is_some_and(|n| n > 0) => "Working",
            Phase::Thinking => "Thinking…",
        };
        let elapsed = match self.seconds {
            n if n >= 3600 => format!("{}h {}m", n / 3600, n / 60 % 60),
            n if n >= 60 => format!("{}m {}s", n / 60, n % 60),
            n => format!("{n}s"),
        };
        Some(format!("{state} · {elapsed} · esc to stop"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quiet_generation_ticks_and_terminal_clears_without_reusing_old_elapsed() {
        let now = Instant::now();
        let mut activity = Activity::default();
        assert!(activity.observe(true, None, Phase::Thinking, now));
        assert_eq!(
            activity.label().as_deref(),
            Some("Thinking… · 0s · esc to stop")
        );
        let initial_phase = activity.phase();
        assert!(activity.tick(now + Duration::from_millis(400)));
        assert_ne!(initial_phase, activity.phase());
        assert!(activity.tick(now + Duration::from_secs(3)));
        assert!(activity.observe(
            true,
            Some(25),
            Phase::Thinking,
            now + Duration::from_secs(3)
        ));
        assert_eq!(
            activity.label().as_deref(),
            Some("Working · 3s · esc to stop")
        );
        let mut seen = [false; 4];
        for step in 0..8 {
            activity.tick(now + Duration::from_millis(3000 + step * 400));
            seen[activity.phase() % 4] = true;
            assert!(activity.label().is_some());
        }
        assert!(
            seen.iter().all(|&hit| hit),
            "chevron cadence must cycle all 4 phases"
        );
        assert!(activity.observe(false, None, Phase::Thinking, now + Duration::from_secs(4)));
        assert!(activity.label().is_none());
        activity.observe(true, Some(0), Phase::Thinking, now + Duration::from_secs(9));
        assert_eq!(
            activity.label().as_deref(),
            Some("Thinking… · 0s · esc to stop")
        );
    }

    #[test]
    fn uncounted_output_keeps_only_elapsed_until_a_positive_estimate_arrives() {
        let now = Instant::now();
        let mut activity = Activity::default();
        activity.observe(true, Some(0), Phase::Thinking, now);
        activity.tick(now + Duration::from_secs(131));
        assert_eq!(
            activity.label().as_deref(),
            Some("Thinking… · 2m 11s · esc to stop")
        );
        activity.observe(
            true,
            Some(1),
            Phase::Thinking,
            now + Duration::from_secs(132),
        );
        assert_eq!(
            activity.label().as_deref(),
            Some("Working · 2m 12s · esc to stop")
        );
        activity.observe(true, None, Phase::Thinking, now + Duration::from_secs(133));
        assert_eq!(
            activity.label().as_deref(),
            Some("Thinking… · 2m 13s · esc to stop")
        );
    }

    #[test]
    fn a_known_phase_names_its_cause_and_reverts_when_it_ends() {
        let now = Instant::now();
        let mut activity = Activity::default();
        assert!(activity.observe(true, None, Phase::Compacting, now));
        assert_eq!(
            activity.label().as_deref(),
            Some("Compacting… · 0s · esc to stop")
        );
        activity.tick(now + Duration::from_secs(95));
        assert_eq!(
            activity.label().as_deref(),
            Some("Compacting… · 1m 35s · esc to stop")
        );
        assert!(activity.observe(
            true,
            None,
            Phase::WaitingForProvider,
            now + Duration::from_secs(96)
        ));
        assert_eq!(
            activity.label().as_deref(),
            Some("Waiting for provider slot · 1m 36s · esc to stop")
        );
        assert!(activity.observe(true, None, Phase::Thinking, now + Duration::from_secs(97)));
        assert_eq!(
            activity.label().as_deref(),
            Some("Thinking… · 1m 37s · esc to stop")
        );
    }

    #[test]
    fn waiting_for_helpers_formats_singular_and_plural() {
        let now = Instant::now();
        let mut activity = Activity::default();
        activity.observe(true, None, Phase::WaitingForHelpers(1), now);
        assert_eq!(
            activity.label().as_deref(),
            Some("Waiting for 1 helper · 0s · esc to stop")
        );
        activity.observe(true, None, Phase::WaitingForHelpers(2), now);
        assert_eq!(
            activity.label().as_deref(),
            Some("Waiting for 2 helpers · 0s · esc to stop")
        );
    }
}
