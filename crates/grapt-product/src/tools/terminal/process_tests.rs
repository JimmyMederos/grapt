//! Process-group PID guards, witnessed without ever sending a signal.
use super::*;

/// A child handle with no process behind it.
#[derive(Debug)]
struct Inert;

impl portable_pty::ChildKiller for Inert {
    fn kill(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(Self)
    }
}

impl portable_pty::Child for Inert {
    fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
        Ok(None)
    }

    fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
        Err(std::io::Error::other("no process behind this handle"))
    }

    fn process_id(&self) -> Option<u32> {
        None
    }
}

/// Only `owned_process_group` runs, and it never signals. `interrupt` and
/// `cancel` would reach killpg(0) or killpg(1) if the guard regressed, so the
/// control is disarmed before any assertion and Drop stays inert.
#[test]
fn a_pid_at_or_below_one_is_refused_before_any_signal() {
    for pid in [0, 1] {
        let mut control = Control {
            child: Box::new(Inert),
            master: None,
            pid,
            signallable: true,
            #[cfg(target_os = "linux")]
            sandbox: None,
            #[cfg(target_os = "linux")]
            settling: None,
            #[cfg(target_os = "linux")]
            group_cleanup: None,
        };
        let group = control.owned_process_group();
        control.signallable = false;
        assert!(
            matches!(group, Err(ControlError::InvalidPid)),
            "pid {pid}: {group:?}"
        );
    }
}
