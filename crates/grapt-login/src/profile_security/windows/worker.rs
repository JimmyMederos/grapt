//! One fixed managed child, owned and joined by its synchronous caller.
use std::{
    io::{self, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use crate::profile_security::{request_budget::RequestBudget, windows_protocol as protocol};

pub(super) struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    requests: u32,
}

impl Worker {
    pub(super) fn spawn() -> io::Result<Self> {
        let root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .filter(|root| root.is_absolute())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "SystemRoot must be absolute")
            })?;
        let mut child = Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
            .env_clear()
            .env("SystemRoot", &root)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                super::SCRIPT,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let Some((input, output)) = pipes else {
            let _killed = child.kill();
            let _joined = child.wait();
            return Err(io::Error::other("profile protection pipes unavailable"));
        };
        Ok(Self {
            child,
            input,
            output,
            requests: 0,
        })
    }

    fn exhausted(&self) -> bool {
        // Overlapping owners cannot turn one child into a service singleton.
        self.requests >= 128
    }

    pub(super) fn acquire(previous: Option<Self>) -> io::Result<Self> {
        if let Some(mut worker) = previous {
            if !worker.exhausted() && worker.child.try_wait()?.is_none() {
                return Ok(worker);
            }
        }
        Self::spawn()
    }

    pub(super) fn run(
        &mut self,
        operation: &str,
        bytes: &[u8],
        budget: &mut RequestBudget,
    ) -> io::Result<Vec<u8>> {
        budget.check()?;
        if self.exhausted() {
            return Err(io::Error::other("profile protection request bound reached"));
        }
        self.requests += 1;
        let id = self.requests;
        let request = protocol::request(id, operation, bytes)?;
        let input = &mut self.input;
        let output = &mut self.output;
        let child = &mut self.child;
        std::thread::scope(|scope| {
            let writer = scope.spawn(move || input.write_all(&request));
            let reader = scope.spawn(move || protocol::read(output));
            let status = (|| loop {
                if reader.is_finished() && writer.is_finished() {
                    return child.try_wait();
                }
                if let Some(status) = child.try_wait()? {
                    return Ok(Some(status));
                }
                budget.pause()?;
            })();
            if status.is_err() {
                let _killed = child.kill();
                let _joined = child.wait();
            }
            let written = writer
                .join()
                .map_err(|_| io::Error::other("profile protection writer failed"))?;
            let captured = reader
                .join()
                .map_err(|_| io::Error::other("profile protection reader failed"))?;
            let status = status?;
            written?;
            let result = protocol::response(id, &captured?)?;
            if status.is_some_and(|status| !status.success()) {
                return Err(crate::profile_security::child_refusal(b""));
            }
            Ok(result)
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _joined = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exited_or_exhausted_child_is_replaced_before_dispatch() -> io::Result<()> {
        let mut worker = Worker::spawn()?;
        worker.child.kill()?;
        worker.child.wait()?;
        let mut replacement = Worker::acquire(Some(worker))?;
        assert!(replacement.child.try_wait()?.is_none());
        replacement.requests = 128;
        let mut fresh = Worker::acquire(Some(replacement))?;
        assert_eq!(fresh.requests, 0);
        assert!(fresh.child.try_wait()?.is_none());
        Ok(())
    }
}
