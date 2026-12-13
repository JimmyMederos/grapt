//! Native pins cross the authenticated helper channel with SCM_RIGHTS.
//! A serialized path alone never reconstructs an approved Linux resource.
use grapt_sandbox::{Policy, WriteTarget};
use nix::sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags};
use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;

/// Why approved write pins could not be handed to the helper.
#[derive(Debug, thiserror::Error)]
pub(super) enum PinSendError {
    #[error("sandbox pin duplication failed")]
    Duplicate(#[source] io::Error),
    #[error("sandbox pin transfer failed")]
    Transfer(#[source] io::Error),
}

/// Why the helper could not rebuild an approved write target from its pin.
#[derive(Debug, thiserror::Error)]
pub(super) enum PinReceiveError {
    #[error("Sandbox write target count exceeds bound")]
    CountBound,
    #[error("Sandbox pin was not received: {0}")]
    Receive(#[source] nix::Error),
    #[error("Sandbox pin metadata is invalid: {0}")]
    Metadata(#[source] nix::Error),
    #[error("Sandbox pin handoff is malformed or truncated")]
    Malformed,
    #[error("Sandbox received pin is unavailable: {0}")]
    Reopen(#[source] nix::Error),
    #[error("{0}")]
    Target(#[from] grapt_sandbox::SandboxError),
}

pub(super) async fn send(
    channel: &tokio::net::UnixStream,
    targets: &[WriteTarget],
) -> Result<(), PinSendError> {
    for target in targets {
        let file = target.duplicate_file().map_err(PinSendError::Duplicate)?;
        channel
            .async_io(tokio::io::Interest::WRITABLE, || {
                sendmsg::<()>(
                    channel.as_raw_fd(),
                    &[IoSlice::new(b"G")],
                    &[ControlMessage::ScmRights(&[file.as_raw_fd()])],
                    MsgFlags::MSG_NOSIGNAL,
                    None,
                )
                .map_err(io::Error::from)
                .and_then(|count| {
                    if count == 1 {
                        Ok(())
                    } else {
                        Err(io::Error::other("sandbox pin transfer was incomplete"))
                    }
                })
            })
            .await
            .map_err(PinSendError::Transfer)?;
    }
    Ok(())
}

struct Descriptors(Vec<RawFd>);
impl Drop for Descriptors {
    fn drop(&mut self) {
        for descriptor in &self.0 {
            let _closed = nix::unistd::close(*descriptor);
        }
    }
}

pub(super) fn receive(
    channel: &std::os::unix::net::UnixStream,
    policy: &Policy,
    paths: &[PathBuf],
) -> Result<Vec<WriteTarget>, PinReceiveError> {
    if paths.len() > grapt_sandbox::MAX_POLICY_PATHS {
        return Err(PinReceiveError::CountBound);
    }
    let mut targets = Vec::with_capacity(paths.len());
    for path in paths {
        let mut marker = [0];
        let mut payload = [IoSliceMut::new(&mut marker)];
        let mut ancillary = nix::cmsg_space!([RawFd; 1]);
        let message = recvmsg::<()>(
            channel.as_raw_fd(),
            &mut payload,
            Some(&mut ancillary),
            MsgFlags::MSG_CMSG_CLOEXEC,
        )
        .map_err(PinReceiveError::Receive)?;
        let mut descriptors = Descriptors(Vec::new());
        let mut unexpected = false;
        for control in message.cmsgs().map_err(PinReceiveError::Metadata)? {
            match control {
                // The fixed ancillary buffer bounds this collection; reject
                // padding-sized extra descriptors too, closing every received pin.
                ControlMessageOwned::ScmRights(fds) => descriptors.0.extend(fds),
                _ => unexpected = true,
            }
        }
        let valid = message.bytes == 1
            && !message
                .flags
                .intersects(MsgFlags::MSG_CTRUNC | MsgFlags::MSG_TRUNC);
        if !valid
            || marker != *b"G"
            || unexpected
            || descriptors.0.len() != 1
            || descriptors.0[0] < 3
        {
            return Err(PinReceiveError::Malformed);
        }
        // Safe OwnedFd adoption via an O_PATH duplicate. The received raw FD
        // remains exclusively owned here until duplication and is always closed
        // by the guard; no parent flags or unrelated descriptors are changed.
        let file = nix::fcntl::open(
            format!("/proc/self/fd/{}", descriptors.0[0]).as_str(),
            nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )
        .map(File::from)
        .map_err(PinReceiveError::Reopen)?;
        targets.push(WriteTarget::from_file(policy, path, file)?);
    }
    Ok(targets)
}
