//! Construction of a held local server, including its process-owned diagnostics.
use super::{
    remote, spawn_local, BoxedRead, BoxedWrite, ConnectionSlot, Declaration, HeldIo,
    LaunchIdentity, LiveIo, LiveServer, McpChannel, McpRegistry, McpSession, ServerEntry, Unusable,
    MAX_LIVE_CONNECTIONS,
};
use std::{path::Path, sync::Arc, time::Duration};

impl McpRegistry {
    /// `location` is no longer read here: the declaration carries its cwd
    /// ALREADY RESOLVED against it, so the spawn uses that. Keeping the
    /// parameter would invite a future edit to spawn in the location while the
    /// identity named the resolved directory, which is precisely the
    /// disagreement the approval binding exists to prevent.
    pub(crate) async fn connect_raw(
        &self,
        location: &str,
        server: &str,
        declaration: &Declaration,
        startup: Arc<super::startup_lease::StartupLease>,
        roots: Arc<super::roots::State>,
    ) -> ServerEntry {
        self.connect_attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(refused) = self.refused_while_closing() {
            return refused;
        }
        // ADMISSION. Refused BEFORE a process is spawned, because a bound
        // enforced after the fact is not a bound. Live and retired count the
        // same: a retired connection a caller still holds is still a child.
        let admitted = match ConnectionSlot::admit(&self.connections, MAX_LIVE_CONNECTIONS) {
            Some(slot) => slot,
            None => {
                return ServerEntry::unusable(Unusable::Failed(format!(
                    "this product already holds {MAX_LIVE_CONNECTIONS} MCP connections"
                )))
            }
        };
        let (command, cwd, environment, timeouts) = match declaration {
            Declaration::Disabled => return ServerEntry::Disabled,
            Declaration::Remote { .. } => {
                return remote::connect(
                    self,
                    location,
                    server,
                    declaration,
                    admitted,
                    startup,
                    roots,
                )
                .await
            }
            Declaration::Local {
                command,
                cwd,
                environment,
                timeouts,
            } => (command, cwd, environment, timeouts),
        };
        let Some(incarnation) = self.next_incarnation() else {
            return ServerEntry::unusable(Unusable::Failed(
                "this process exhausted its MCP connection identities".to_owned(),
            ));
        };
        // Spawned in the declaration's RESOLVED working directory. The bare
        // "." this used before meant a server ran in whatever directory the
        // product happened to be started from, which is neither the project a
        // user configured it for nor anything an approval could truthfully
        // name. `cwd` defaults to the location and is resolved against it, so
        // the default is unchanged and a configured value is honoured.
        let root = Path::new(cwd);
        let trace = super::startup_trace::StartupTrace::new(server, incarnation);
        let launched = match spawn_local(command, root, environment) {
            Ok(launched) => launched,
            Err(reason) => return ServerEntry::unusable(Unusable::Failed(reason.to_string())),
        };
        trace.mark("spawn");
        let (mut process, program) = launched;
        let capture = super::stderr::Capture::default();
        for value in environment.values().chain(command.iter().skip(1)) {
            capture.protect(value);
        }
        let (reader, stdin, stdout) = match take_stdio(&mut process.child, &capture) {
            Ok(stdio) => stdio,
            Err(reason) => return ServerEntry::unusable(Unusable::Failed(reason.to_string())),
        };
        let mut channel = McpChannel::new(
            Box::new(stdout) as BoxedRead,
            Box::new(stdin) as BoxedWrite,
            self.bounds,
        )
        .with_startup_trace(trace)
        .with_startup_lease(startup)
        .with_roots(roots.clone());
        let mut session = McpSession::declared(self.session_bounds);
        match self
            .start_channel(&mut channel, &mut session, *timeouts, location, server)
            .await
        {
            Ok(started) => ServerEntry::Live(Box::new(LiveServer {
                roots,
                notifications: None,
                remote_actor: None,
                timeouts: *timeouts,
                stderr: Some(capture),
                launch: LaunchIdentity {
                    declaration: Arc::new(declaration.clone()),
                    program,
                    // THE ACTUAL DIRECTORY, not the location. An approval binds
                    // the exact program, arguments and cwd; naming the location
                    // while the child ran somewhere else would bind an approval
                    // to a launch that never happened.
                    cwd: cwd.clone(),
                    arguments: command.iter().skip(1).cloned().collect(),
                    incarnation,
                },
                identity: started.identity,
                catalog: started.catalog,
                io: Arc::new(HeldIo::new(LiveIo {
                    _slot: admitted,
                    channel,
                    session,
                    child: Some(process),
                    stderr_reader: Some(reader),
                    _remote: None,
                })),
            })),
            // The process is dropped here, and its group ends the whole tree: a
            // server that failed its startup does not keep running unattended.
            Err(failure) => startup_failed(process, reader, &capture, failure).await,
        }
    }
}

impl McpRegistry {
    /// Retire every held connection and end each local server's process tree,
    /// for service shutdown.
    ///
    /// An idle stdio server waits on its stdin for as long as the product
    /// holds the pipe, and a read still pending on its output can hold the
    /// runtime's shutdown open (on Windows such reads run on blocking
    /// threads). Waiting for the last holder's drop is therefore not enough:
    /// the tree is ended and reaped here, within `grace`, so the process can
    /// exit and the next one can reuse the profile.
    pub async fn close_connections(
        &self,
        grace: Duration,
    ) -> Result<(), tokio::time::error::Elapsed> {
        self.connections_closing
            .store(true, std::sync::atomic::Ordering::Release);
        let released = std::mem::take(&mut *self.entries.lock().await);
        self.changed.notify_waiters();
        let mut live = Vec::new();
        for (_, held) in released {
            for token in held.starting.values().filter_map(std::sync::Weak::upgrade) {
                token.retire();
            }
            for (_, entry) in held.entries {
                super::retention::retire(&entry);
                if let ServerEntry::Live(server) = entry {
                    live.push(server);
                }
            }
        }
        tokio::time::timeout(grace, async {
            let mut set = tokio::task::JoinSet::new();
            for server in live {
                set.spawn(async move {
                    server.io.io().lock().await.end_local().await;
                });
            }
            while set.join_next().await.is_some() {}
        })
        .await
    }
}

impl McpRegistry {
    pub(super) fn refused_while_closing(&self) -> Option<ServerEntry> {
        self.connections_closing
            .load(std::sync::atomic::Ordering::Acquire)
            .then(|| {
                ServerEntry::unusable(Unusable::Failed(
                    "this service is shutting down and starts no MCP server".to_owned(),
                ))
            })
    }
}

impl LiveIo {
    /// End a local server's whole tree, reap it, and drain its stderr.
    async fn end_local(&mut self) {
        if let Some(process) = self.child.as_mut() {
            if let Err(reason) = process.kill_tree() {
                grapt_tools::diagnostics::report(format!(
                    "MCP_SHUTDOWN_KILL_FAILED reason={reason}"
                ));
            }
            if let Err(reason) = process.child.wait().await {
                grapt_tools::diagnostics::report(format!(
                    "MCP_SHUTDOWN_REAP_FAILED reason={reason}"
                ));
            }
        }
        if let Some(reader) = self.stderr_reader.take() {
            reader.finish().await;
        }
    }
}

/// Start draining the child's stderr into `capture`, and take its stdio.
fn take_stdio(
    child: &mut tokio::process::Child,
    capture: &super::stderr::Capture,
) -> Result<
    (
        super::stderr::Reader,
        tokio::process::ChildStdin,
        tokio::process::ChildStdout,
    ),
    StdioError,
> {
    let Some(stderr) = child.stderr.take() else {
        return Err(StdioError::MissingStderr);
    };
    let reader = super::stderr::Reader::start(stderr, capture.clone());
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(StdioError::MissingStdinOrStdout);
    };
    Ok((reader, stdin, stdout))
}

/// Report a failed startup with its sanitised reason and stderr tail.
async fn startup_failed(
    process: super::spawn::LocalProcess,
    reader: super::stderr::Reader,
    capture: &super::stderr::Capture,
    failure: super::StartFailure,
) -> ServerEntry {
    // Stop the whole tree first, so a descendant retaining stderr
    // cannot extend the reader's 250 ms drain grace.
    let _ = process.kill_tree();
    let tail = reader.finish().await;
    let reason = match failure.reason {
        Unusable::Failed(detail) => Unusable::Failed(capture.sanitise(&detail)),
        reason => reason,
    };
    ServerEntry::Unusable(reason, Some(failure.phase), tail)
}

#[derive(Debug, thiserror::Error)]
enum StdioError {
    #[error("the local MCP server exposed no stderr pipe")]
    MissingStderr,
    #[error("the local MCP server exposed no usable stdio")]
    MissingStdinOrStdout,
}
