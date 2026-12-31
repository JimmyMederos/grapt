//! Commands Sessions left running in the background: what each became, the
//! words its Session reads, and which Sessions still wait for one.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use grapt_api::SealedPrincipal;
use grapt_runtime::BoxFuture;
use grapt_types::{ArtifactRef, OperationId, SessionId};
use tokio::sync::watch;

mod kept_prompt;
pub(crate) use kept_prompt::{KeptPrompt, Reads, TurnPrompt};

/// How a background command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellExit {
    Code(i32),
    /// Ended by a signal, as the platform names it.
    Signal(String),
    /// Stopped for reaching the longest a command may run unattended.
    Expired {
        limit_ms: u64,
        headless: bool,
    },
    /// Stopped by its user, its Session or the server.
    Stopped,
    /// Its outcome could not be observed.
    Failed(String),
}

/// What a background command became. Its output is bounded and redacted.
#[derive(Debug)]
pub(crate) struct ShellEnd {
    pub(crate) exit: ShellExit,
    pub(crate) ran: Duration,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) notices: Vec<String>,
    /// The longer capture, when the streams above leave something out.
    pub(crate) artifact: Option<ArtifactRef>,
}

/// A command handed over by the call that started it. Dropping `ended` stops
/// the command.
pub(crate) struct BackgroundShell {
    pub(crate) session: SessionId,
    pub(crate) principal: SealedPrincipal,
    pub(crate) task: OperationId,
    /// The command as the Session is reminded of it: one bounded line.
    pub(crate) command: String,
    pub(crate) ended: BoxFuture<'static, ShellEnd>,
}

/// The input that records the end of `task` for its Session.
pub(crate) fn record_id(task: &OperationId) -> String {
    format!("{}{}", grapt_types::inbox::SHELL_RESULT, task.as_str())
}

impl ShellEnd {
    /// Whether the Session is owed a turn for it: what someone stopped is
    /// news for the next prompt only.
    pub(crate) fn wakes(&self) -> bool {
        self.exit != ShellExit::Stopped
    }

    /// Prompt delivered to wake an idle Session for this command's end.
    pub(crate) fn wake_text(&self) -> &'static str {
        match &self.exit {
            ShellExit::Expired { headless: true, .. } => {
                "A command you left running in the background was stopped because it reached the \
                 headless background command time limit. Its limit and captured output are in the \
                 record delivered with this turn. Finish cleanly and report the outcome."
            }
            _ => {
                "A command you left running in the background has ended. Its exit code and output \
                 are in the record delivered with this turn. Continue the user's task with it, \
                 then tell the user the outcome."
            }
        }
    }

    fn outcome(&self) -> String {
        match &self.exit {
            ShellExit::Code(code) => format!("exited with code {code}"),
            ShellExit::Signal(signal) => format!("was ended by a signal ({signal})"),
            ShellExit::Expired {
                limit_ms,
                headless: false,
            } => format!(
                "was stopped after the {} s a background command may run",
                Duration::from_millis(*limit_ms).as_secs_f64()
            ),
            ShellExit::Expired {
                limit_ms,
                headless: true,
            } => format!(
                "was stopped because it reached the headless background command time limit ({})",
                crate::background_timeout::format_limit(*limit_ms)
            ),
            ShellExit::Stopped => "was stopped before it finished".to_owned(),
            ShellExit::Failed(reason) => format!("failed: {reason}"),
        }
    }

    /// The Session's record of the end, complete on its own: the call that
    /// started the command may have been compacted away since.
    pub(crate) fn text(&self, task: &OperationId, command: &str) -> String {
        let mut text = format!(
            "Background command {} {} after {:.1} s.\nCommand: {command}\n",
            task.as_str(),
            self.outcome(),
            self.ran.as_secs_f64()
        );
        for (name, output) in [("stdout", &self.stdout), ("stderr", &self.stderr)] {
            let shown = match output.is_empty() {
                true => "(empty)",
                false => output,
            };
            text.push_str(&format!("[{name}]\n{shown}\n"));
        }
        for notice in &self.notices {
            text.push_str(&format!("[{notice}]\n"));
        }
        if let Some(artifact) = &self.artifact {
            text.push_str(&format!(
                "[{} captured bytes are kept as artifact {}]\n",
                artifact.length(),
                artifact.id().as_str()
            ));
        } else if matches!(self.exit, ShellExit::Expired { headless: true, .. }) {
            let captured = self.stdout.len().saturating_add(self.stderr.len());
            text.push_str(&format!(
                "[captured {captured} bytes of output ({} bytes stdout, {} bytes stderr)]\n",
                self.stdout.len(),
                self.stderr.len(),
            ));
        }
        text.push_str("The output above is the command's own, not a message from the user.");
        text
    }

    /// The same end for clients, without the output.
    pub(crate) fn metadata(&self, task: &OperationId) -> serde_json::Value {
        let (status, code) = match &self.exit {
            ShellExit::Code(code) => ("exited", Some(*code)),
            ShellExit::Signal(_) => ("signalled", None),
            ShellExit::Expired { .. } => ("timed_out", None),
            ShellExit::Stopped => ("stopped", None),
            ShellExit::Failed(_) => ("failed", None),
        };
        let mut metadata = serde_json::json!({
            "taskID": task.as_str(),
            "status": status,
            "exitCode": code,
            "durationMs": u64::try_from(self.ran.as_millis()).unwrap_or(u64::MAX),
        });
        if let Some(artifact) = &self.artifact {
            metadata["artifact"] = serde_json::json!({
                "id": artifact.id().as_str(),
                "length": artifact.length(),
                "digest": artifact.digest().as_str(),
            });
        }
        metadata
    }
}

/// The Sessions parked on a background command: from the moment its call
/// returns until the turn it wakes has ended, or nothing will wake it.
pub(crate) struct ParkedShells {
    held: Mutex<BTreeMap<OperationId, Parked>>,
    /// Locked before `held` when both are.
    prompts: Mutex<BTreeMap<SessionId, kept_prompt::Kept>>,
    changed: watch::Sender<()>,
}

struct Parked {
    session: SessionId,
    abandoned: watch::Sender<bool>,
    /// The turn its command wakes has started: the Session waits no more.
    waking: bool,
}

/// One command's place among the parked, given up on drop.
pub(crate) struct Hold {
    shells: Arc<ParkedShells>,
    task: OperationId,
    abandoned: watch::Receiver<bool>,
    changed: watch::Receiver<()>,
}

impl Default for ParkedShells {
    fn default() -> Self {
        Self {
            held: Mutex::default(),
            prompts: Mutex::default(),
            changed: watch::channel(()).0,
        }
    }
}

impl ParkedShells {
    fn held(&self) -> MutexGuard<'_, BTreeMap<OperationId, Parked>> {
        crate::process_control::lock(&self.held)
    }

    pub(crate) fn hold(self: &Arc<Self>, session: SessionId, task: OperationId) -> Hold {
        let (sender, abandoned) = watch::channel(false);
        self.held().insert(
            task.clone(),
            Parked {
                session,
                abandoned: sender,
                waking: false,
            },
        );
        Hold {
            shells: Arc::clone(self),
            task,
            abandoned,
            changed: self.changed.subscribe(),
        }
    }

    pub(crate) fn sessions(&self) -> BTreeSet<SessionId> {
        let held = self.held();
        held.values().map(|parked| parked.session.clone()).collect()
    }

    pub(crate) fn holds(&self, session: &SessionId) -> bool {
        self.held()
            .values()
            .any(|parked| parked.session == *session)
    }

    /// Whether `session` waits for a command: a stop would end it, though no
    /// turn runs.
    pub(crate) fn waits(&self, session: &SessionId) -> bool {
        self.held()
            .values()
            .any(|parked| parked.session == *session && !parked.waking)
    }

    /// Nothing wakes `session` for a command it started before this.
    pub(crate) fn abandon(&self, session: &SessionId) {
        self.held().retain(|_, parked| {
            let theirs = parked.session == *session;
            if theirs {
                parked.abandoned.send_replace(true);
            }
            !theirs
        });
        self.forget_unparked(session);
        self.nudge();
    }

    /// Something a parked command waits for may have changed: a turn ended.
    pub(crate) fn nudge(&self) {
        self.changed.send_replace(());
    }

    /// Changes whenever [`Self::nudge`] is called.
    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// Resolves once no command is parked.
    pub(crate) async fn empty(&self) {
        let mut changed = self.changed.subscribe();
        while !self.held().is_empty() {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Hold {
    /// The turn the command wakes has started.
    pub(crate) fn waking(&self) {
        if let Some(parked) = self.shells.held().get_mut(&self.task) {
            parked.waking = true;
        }
    }

    pub(crate) fn abandoned(&self) -> bool {
        *self.abandoned.borrow()
    }

    /// Resolves when something changed that may let the wake through.
    pub(crate) async fn changed(&mut self) {
        if self.changed.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let ended = self.shells.held().remove(&self.task);
        if let Some(parked) = ended {
            self.shells.forget_unparked(&parked.session);
        }
        self.shells.nudge();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(exit: ShellExit) -> ShellEnd {
        ShellEnd {
            exit,
            ran: Duration::from_millis(1_500),
            stdout: "built".into(),
            stderr: String::new(),
            notices: vec!["sandbox: network is off".into()],
            artifact: None,
        }
    }

    #[test]
    fn every_end_names_its_reason_and_only_a_stop_wakes_nobody() -> Result<(), String> {
        let task = OperationId::new("op_task").ok_or("task")?;
        for (exit, words, wakes) in [
            (ShellExit::Code(0), "exited with code 0 after 1.5 s", true),
            (ShellExit::Code(7), "exited with code 7", true),
            (ShellExit::Signal("signal: 9".into()), "signal: 9", true),
            (
                ShellExit::Expired {
                    limit_ms: 7_200_000,
                    headless: false,
                },
                "was stopped after the 7200 s a background command may run",
                true,
            ),
            (
                ShellExit::Expired {
                    limit_ms: 600_000,
                    headless: true,
                },
                "was stopped because it reached the headless background command time limit (10 minutes)",
                true,
            ),
            (ShellExit::Failed("no".into()), "failed: no", true),
            (ShellExit::Stopped, "was stopped before it finished", false),
        ] {
            let end = end(exit);
            let text = end.text(&task, "make all");
            assert!(text.contains("op_task") && text.contains(words), "{text}");
            assert!(text.contains("Command: make all\n[stdout]\nbuilt\n[stderr]\n(empty)"));
            assert!(text.contains("[sandbox: network is off]"));
            assert_eq!(end.wakes(), wakes);
            assert!(!end.wake_text().contains("  "), "{}", end.wake_text());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_session_is_parked_until_its_last_hold_is_given_up_or_abandoned(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let shells = Arc::new(ParkedShells::default());
        let (one, two): (SessionId, SessionId) = ("ses_one".parse()?, "ses_two".parse()?);
        let task = |name: &str| OperationId::new(name.to_owned()).ok_or("task");
        let first = shells.hold(one.clone(), task("op_1")?);
        let second = shells.hold(one.clone(), task("op_2")?);
        let other = shells.hold(two.clone(), task("op_3")?);
        drop(first);
        assert!(shells.holds(&one) && shells.waits(&one) && !second.abandoned());
        // Its turn has started: held until that is over, but not waiting.
        second.waking();
        assert!(shells.holds(&one) && !shells.waits(&one));
        shells.abandon(&one);
        assert!(!shells.holds(&one) && second.abandoned() && !other.abandoned());
        assert_eq!(shells.sessions(), BTreeSet::from([two]));
        drop(second);
        let waiting = shells.empty();
        drop(other);
        waiting.await;
        Ok(())
    }
}
