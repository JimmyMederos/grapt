// SPDX-License-Identifier: MIT OR Apache-2.0
//! Process identity on Windows: this client's own binding, and the server of
//! a connected named pipe checked against the endpoint. The native calls are
//! the vendored `se-windows-ipc-client`'s; this crate stays free of unsafe.
use crate::peer::{PeerBinding, Principal};
use crate::wire::StartIdentity;
use crate::{IpcError, Sha256Hex, HELLO_TIMEOUT};
use se_windows_ipc_client::ErrorKind;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::time::Duration;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

/// All pipe instances are busy: another client is being served.
const ERROR_PIPE_BUSY: i32 = 231;

/// `SECURITY_IDENTIFICATION`: a server may identify this client but never
/// impersonate it, so a pipe squatter gains nothing before `verify` refuses it.
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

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

/// Open the pipe `name`, waiting out busy instances within the hello bound.
pub(crate) async fn open(name: &str) -> Result<NamedPipeClient, IpcError> {
    let attempt = async {
        loop {
            match ClientOptions::new()
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(name)
            {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                opened => return opened.map_err(IpcError::from),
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
