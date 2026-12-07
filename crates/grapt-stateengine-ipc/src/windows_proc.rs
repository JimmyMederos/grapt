// SPDX-License-Identifier: MIT OR Apache-2.0
//! Process identity on Windows: this client's own binding, and the server of
//! a connected named pipe checked against the endpoint. The native calls are
//! the vendored `se-windows-ipc-client`'s; this crate stays free of unsafe.
use crate::peer::{PeerBinding, Principal};
use crate::wire::StartIdentity;
use crate::{IpcError, Sha256Hex, HELLO_TIMEOUT};
use se_windows_ipc_client::{connect_pipe_overlapped, ErrorKind};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::task::AbortHandle;

/// All pipe instances are busy: another client is being served.
const ERROR_PIPE_BUSY: i32 = 231;

/// This process's own peer binding, hashing at most `max_image_bytes` of the
/// executable the kernel mapped to start it.
pub fn observe_self(max_image_bytes: u64) -> Result<PeerBinding, IpcError> {
    let observed = se_windows_ipc_client::observe_self_process().map_err(refused)?;
    Ok(PeerBinding {
        principal: Principal::Windows(observed.owner_sid().to_owned()),
        pid: observed.pid(),
        started: StartIdentity::Windows {
            creation_filetime: observed.creation_filetime(),
        },
        image_sha256: hashed(
            observed.image_file(),
            "this client's image",
            max_image_bytes,
        )?,
    })
}

/// What identifies the host's process instance to the server check.
pub(crate) struct Instance {
    pub(crate) sid: String,
    pub(crate) pid: u32,
    pub(crate) creation_filetime: u64,
    pub(crate) executable: Vec<u16>,
}

struct PipeOpenGuard {
    queued: AbortHandle,
    cancelled: Arc<AtomicBool>,
}

impl Drop for PipeOpenGuard {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.queued.abort();
    }
}

/// Open the pipe `name`, waiting out busy instances within the hello bound.
pub(crate) async fn open(name: &str) -> Result<NamedPipeClient, IpcError> {
    let name = Arc::<OsStr>::from(OsStr::new(name));
    let attempt = async {
        loop {
            let name = Arc::clone(&name);
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_cancelled = Arc::clone(&cancelled);
            let task = tokio::task::spawn_blocking(move || {
                if worker_cancelled.load(Ordering::Acquire) {
                    return None;
                }
                let result = connect_pipe_overlapped(&name);
                // Tokio can only abort a blocking task before it starts.
                // Drop any client here if its waiter left during the open.
                (!worker_cancelled.load(Ordering::Acquire)).then_some(result)
            });
            let guard = PipeOpenGuard {
                queued: task.abort_handle(),
                cancelled,
            };
            let result = task
                .await
                .map_err(std::io::Error::other)?
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Interrupted))?;
            drop(guard);
            match result {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) if error.kind() == ErrorKind::InvalidInput => {
                    return Err(IpcError::Endpoint(error.to_string()));
                }
                Err(error) => {
                    return Err(error.raw_os_error().map_or_else(
                        || std::io::Error::other(error).into(),
                        |code| std::io::Error::from_raw_os_error(code).into(),
                    ));
                }
                Ok(pipe) => return Ok(pipe),
            }
        }
    };
    tokio::time::timeout(HELLO_TIMEOUT, attempt)
        .await
        .map_err(|_| IpcError::Timeout(HELLO_TIMEOUT))?
}

/// The connected pipe's server, proved owner-only and the `expected` process
/// instance, with the SHA-256 of the image it was started from. The process
/// stays pinned while its image is hashed and must still be running after.
/// Every native query and file read runs off the async executor, so a stalled
/// Win32 call can never block the caller's deadline or stop signal.
pub(crate) async fn verify(
    pipe: NamedPipeClient,
    expected: Instance,
    max_image_bytes: u64,
) -> Result<(NamedPipeClient, Sha256Hex), IpcError> {
    tokio::task::spawn_blocking(move || {
        let image = verify_blocking(&pipe, &expected, max_image_bytes)?;
        Ok((pipe, image))
    })
    .await
    .map_err(|_| IpcError::Binary("the server check did not complete".into()))?
}

fn verify_blocking(
    pipe: &NamedPipeClient,
    expected: &Instance,
    max_image_bytes: u64,
) -> Result<Sha256Hex, IpcError> {
    use std::os::windows::io::AsHandle;
    let server = se_windows_ipc_client::verify_connected_pipe(pipe.as_handle(), expected.pid)
        .map_err(refused)?;
    let differs = if server.owner_sid() != expected.sid {
        Some("the server runs as another user")
    } else if server.creation_filetime() != expected.creation_filetime {
        Some("the server process started at another time")
    } else if server.image_path_utf16() != expected.executable {
        Some("the server runs another executable than the endpoint names")
    } else {
        None
    };
    if let Some(differs) = differs {
        return Err(IpcError::PeerMismatch(differs.into()));
    }
    let image = hashed(server.image_file(), "the server image", max_image_bytes)?;
    if !server.is_still_live().map_err(refused)? {
        return Err(IpcError::PeerMismatch(
            "the server exited while its image was hashed".into(),
        ));
    }
    Ok(image)
}

/// The SHA-256 of `file` from its start, at most `max_bytes`.
fn hashed(mut file: &File, label: &str, max_bytes: u64) -> Result<Sha256Hex, IpcError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| IpcError::Binary(format!("{label}: {error}")))?;
    crate::binary::sha256_read(file, label, max_bytes)
}

/// A refused or failed check: what could not be observed is an I/O failure,
/// anything else a server that is not proved to be the host.
fn refused(error: se_windows_ipc_client::Error) -> IpcError {
    match error.kind() {
        ErrorKind::Absent | ErrorKind::Unreadable => IpcError::Io(std::io::Error::other(error)),
        _ => IpcError::PeerMismatch(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{poll_fn, Future};
    use std::sync::mpsc;
    use std::task::Poll;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ServerOptions;
    use tokio::runtime::Builder;
    use tokio::time::timeout;

    #[tokio::test]
    async fn local_pipe_rejects_ambiguous_name_and_transfers_bytes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let name = format!(r"\\.\pipe\grapt-ipc-client-{}", std::process::id());
        let rejected = open(&format!("{name}.")).await;
        assert!(
            matches!(&rejected, Err(IpcError::Endpoint(reason)) if reason.contains("local pipe name")),
            "{rejected:?}"
        );

        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)?;
        tokio::time::timeout(HELLO_TIMEOUT, async {
            let mut client = open(&name).await?;
            server.connect().await?;
            client.write_all(b"ping").await?;
            let mut request = [0; 4];
            server.read_exact(&mut request).await?;
            assert_eq!(&request, b"ping");
            server.write_all(b"pong").await?;
            let mut response = [0; 4];
            client.read_exact(&mut response).await?;
            assert_eq!(&response, b"pong");
            Ok::<_, IpcError>(())
        })
        .await??;
        Ok(())
    }

    #[test]
    fn cancelled_queued_open_never_reaches_the_server() -> Result<(), Box<dyn std::error::Error>> {
        Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?
            .block_on(async {
                let name = format!(r"\\.\pipe\grapt-ipc-cancel-{}", std::process::id());
                let server = ServerOptions::new()
                    .first_pipe_instance(true)
                    .create(&name)?;
                let mut accept = Box::pin(server.connect());
                poll_fn(|context| {
                    assert!(accept.as_mut().poll(context).is_pending());
                    Poll::Ready(())
                })
                .await;

                // Hold the only blocking worker until the queued open is dropped.
                let (release, wait) = mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || wait.recv_timeout(HELLO_TIMEOUT));
                let mut attempt = Box::pin(open(&name));
                poll_fn(|context| {
                    assert!(attempt.as_mut().poll(context).is_pending());
                    Poll::Ready(())
                })
                .await;
                drop(attempt);

                let fence = tokio::task::spawn_blocking(|| {});
                release.send(())?;
                timeout(HELLO_TIMEOUT, blocker).await???;
                timeout(HELLO_TIMEOUT, fence).await??;
                let accepted = timeout(Duration::from_millis(500), accept.as_mut()).await;
                assert!(
                    accepted.is_err(),
                    "the server observed a cancelled pipe open: {accepted:?}"
                );

                let _client = open(&name).await?;
                timeout(HELLO_TIMEOUT, accept).await??;
                Ok(())
            })
    }
}
