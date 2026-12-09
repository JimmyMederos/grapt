//! A draft round-trips through the user's own editor.
//!
//! The interface parks its input owner, hands the terminal back, and a worker
//! runs `$VISUAL` (or `$EDITOR`) on a private copy of the draft. The frame loop
//! keeps serving the backend but neither reads keys nor paints until the
//! worker reports; then it takes the terminal again and resumes input. Every
//! way the editor can end, including a failed spawn, a non-zero exit, a signal
//! or a close of the interface, comes back through that one path.
#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub(crate) use unix::Slot;

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(crate) use windows::Slot;

/// Why the draft could not be edited externally. Every refusal keeps the
/// draft that was in the composer.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EditorError {
    #[cfg(unix)]
    #[error("Set $VISUAL or $EDITOR to edit the draft in an external editor")]
    Unset,
    #[cfg(unix)]
    #[error("{0}")]
    Hold(#[from] crate::startup_input::HoldError),
    #[error("Cannot hand the terminal to the editor: {0}; draft kept")]
    Release(#[source] std::io::Error),
    #[cfg(unix)]
    #[error("Cannot prepare the draft file: {0}; draft kept")]
    Draft(#[source] std::io::Error),
    #[cfg(unix)]
    #[error("Cannot start the editor: {0}; draft kept")]
    Spawn(#[source] std::io::Error),
    #[cfg(unix)]
    #[error("Cannot wait for the editor: {0}; draft kept")]
    Wait(#[source] std::io::Error),
    #[cfg(unix)]
    #[error("The editor exited with status {0}; draft kept")]
    ExitCode(i32),
    #[cfg(unix)]
    #[error("The editor was ended by signal {0}; draft kept")]
    Signaled(i32),
    #[cfg(unix)]
    #[error("The edited draft is no longer a regular file; draft kept")]
    NotRegular,
    #[cfg(unix)]
    #[error("The editor was stopped because the interface is closing; draft kept")]
    Cancelled,
    #[cfg(unix)]
    #[error("Cannot read the edited draft: {0}; draft kept")]
    Read(#[source] std::io::Error),
    #[cfg(unix)]
    #[error("The edited draft exceeds 64 KiB; draft kept")]
    TooLarge,
    #[cfg(unix)]
    #[error("The edited draft is not UTF-8 text; draft kept")]
    NotText(#[source] std::string::FromUtf8Error),
    #[cfg(unix)]
    #[error("The editor worker stopped before reporting; draft kept")]
    WorkerStopped,
    #[cfg(windows)]
    #[error("Editing a draft in an external editor is not available on Windows yet")]
    Unsupported,
}
