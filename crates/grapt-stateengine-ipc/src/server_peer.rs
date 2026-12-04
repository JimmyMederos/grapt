// SPDX-License-Identifier: MIT OR Apache-2.0
//! Authenticating the host before the owner proof leaves this process: the
//! kernel's view of the connected server (user, process, start time and
//! executable) must match the endpoint, and its executable the pinned image.
use crate::Endpoint;
#[cfg(any(target_os = "linux", windows))]
use crate::{IpcError, Principal, Sha256Hex};

/// The stream a verified connection runs over on this platform.
#[cfg(target_os = "linux")]
pub type NativeStream = tokio::net::UnixStream;
/// The stream a verified connection runs over on this platform.
#[cfg(windows)]
pub type NativeStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// A connected stream whose server process was checked against its endpoint
/// and the pinned host image, carrying that same endpoint and its owner
/// credential. Only [`connect`] makes one, so no unchecked stream ever
/// receives the owner proof, and the handshake can only be checked against
/// the endpoint the server was verified against.
pub struct VerifiedPeer<S> {
    pub(crate) stream: S,
    pub(crate) endpoint: Endpoint,
}

impl<S> std::fmt::Debug for VerifiedPeer<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("VerifiedPeer(..)")
    }
}

/// Connect to the host's Unix socket and verify the process behind it: the
/// same user as `principal`, the endpoint's process id, start time and
/// executable path, and an executable (hashed up to `max_image_bytes`) that
/// is `pinned_image`, which the endpoint must name too. The user, start time
/// and path are read again after hashing, so the image hashed is the one the
/// same process still runs. Windows checks the same over a named pipe; other
/// platforms have no verified connection yet and so cannot reach a host.
#[cfg(target_os = "linux")]
pub async fn connect(
    endpoint: &Endpoint,
    principal: &Principal,
    pinned_image: &Sha256Hex,
    max_image_bytes: u64,
) -> Result<VerifiedPeer<NativeStream>, IpcError> {
    use crate::wire::{NativePath, StartIdentity};
    use std::os::unix::ffi::OsStrExt;
    let Principal::Unix(uid) = principal else {
        return Err(IpcError::PeerMismatch(
            "a Unix host needs a Unix principal".into(),
        ));
    };
    let file = endpoint.file();
    if !crate::binary::same_digest(&file.image_sha256, pinned_image) {
        return Err(IpcError::BinaryMismatch);
    }
    let owner = &file.epoch.owner;
    let (StartIdentity::Linux { start_ticks }, NativePath::UnixBytes(executable)) =
        (owner.started, &owner.executable)
    else {
        return Err(IpcError::PeerMismatch(
            "the host did not start on Linux".into(),
        ));
    };
    let expected = crate::linux_proc::Instance {
        uid: *uid,
        start_ticks,
        executable: std::path::PathBuf::from(std::ffi::OsStr::from_bytes(executable)),
    };
    let socket = endpoint
        .unix_socket()
        .ok_or_else(|| IpcError::Endpoint("the host does not listen on a Unix socket".into()))?;
    let stream = tokio::net::UnixStream::connect(socket).await?;
    let credentials = stream.peer_cred()?;
    if credentials.uid() != *uid {
        return Err(IpcError::PeerMismatch(
            "the server runs as another user".into(),
        ));
    }
    let pid = credentials
        .pid()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid == owner.pid)
        .ok_or_else(|| IpcError::PeerMismatch("the server is not the endpoint's process".into()))?;
    let directory = crate::linux_proc::process(pid);
    crate::linux_proc::observe(&directory)?.matches(&expected)?;
    let hashed = directory.clone();
    let (image, hashed_file, open_image) = tokio::task::spawn_blocking(move || {
        crate::linux_proc::hashed_image(&hashed, max_image_bytes)
    })
    .await
    .map_err(|_| IpcError::Binary("the server image could not be hashed".into()))??;
    // The same process instance, user and executable throughout, and the
    // file it runs is the very file that was hashed.
    crate::linux_proc::observe(&directory)?.matches(&expected)?;
    if crate::linux_proc::executable_id(&directory)? != hashed_file {
        return Err(IpcError::PeerMismatch(
            "the server's executable is not the file that was hashed".into(),
        ));
    }
    // Held open until now, so its device and inode could not be reused.
    drop(open_image);
    if !crate::binary::same_digest(&image, pinned_image) {
        return Err(IpcError::BinaryMismatch);
    }
    Ok(VerifiedPeer {
        stream,
        endpoint: endpoint.clone(),
    })
}

/// Connect to the host's named pipe and verify the server behind it: a pipe
/// whose protected access list grants `principal` alone, served by the
/// endpoint's process of the same user, start time and exact executable
/// path, whose image (hashed up to `max_image_bytes` while the process is
/// pinned) is `pinned_image`, which the endpoint must name too.
#[cfg(windows)]
pub async fn connect(
    endpoint: &Endpoint,
    principal: &Principal,
    pinned_image: &Sha256Hex,
    max_image_bytes: u64,
) -> Result<VerifiedPeer<NativeStream>, IpcError> {
    use crate::wire::{NativePath, StartIdentity};
    let Principal::Windows(sid) = principal else {
        return Err(IpcError::PeerMismatch(
            "a Windows host needs a Windows principal".into(),
        ));
    };
    let file = endpoint.file();
    if !crate::binary::same_digest(&file.image_sha256, pinned_image) {
        return Err(IpcError::BinaryMismatch);
    }
    let owner = &file.epoch.owner;
    let (StartIdentity::Windows { creation_filetime }, NativePath::WindowsUtf16(executable)) =
        (owner.started, &owner.executable)
    else {
        return Err(IpcError::PeerMismatch(
            "the host did not start on Windows".into(),
        ));
    };
    let pipe = endpoint
        .windows_pipe()
        .ok_or_else(|| IpcError::Endpoint("the host does not listen on a named pipe".into()))?;
    let stream = crate::windows_proc::open(pipe).await?;
    let expected = crate::windows_proc::Instance {
        sid: sid.clone(),
        pid: owner.pid,
        creation_filetime,
        executable: executable.clone(),
    };
    let (stream, image) = crate::windows_proc::verify(stream, expected, max_image_bytes).await?;
    if !crate::binary::same_digest(&image, pinned_image) {
        return Err(IpcError::BinaryMismatch);
    }
    Ok(VerifiedPeer {
        stream,
        endpoint: endpoint.clone(),
    })
}
