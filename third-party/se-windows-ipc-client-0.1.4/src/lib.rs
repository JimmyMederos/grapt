//! Safe Windows local IPC client verification, private state-file reader and
//! profile protection for embedders.
//!
//! An embedding program that forbids `unsafe` code can use this crate to read
//! a small file from a StateEngine private state directory and to verify the
//! process on the other end of a connected local pipe, under the Windows
//! security rules the runtime applies to its own state and pipes:
//!
//! - [`PrivateStateDir`] opens a state directory only when it is a real
//!   directory on a local disk (not a reparse point or a network share) owned
//!   by the current user, whose DACL is
//!   protected and grants access to no one but the current user and the local
//!   system account. Each [`PrivateStateDir::read_leaf_bounded`] read opens one
//!   literal name relative to that pinned directory and applies the same rules
//!   to the file, plus a single hard link and a size bound.
//! - [`observe_self_process`] reports this process's owner, birth and image.
//! - [`connect_pipe`] opens the client end of a local pipe so its server can
//!   identify but never impersonate this process; pass it to
//!   [`verify_connected_pipe`].
//! - [`verify_connected_pipe`] proves a connected pipe is protected for the
//!   current user alone and that its server is the expected live process of
//!   the same user, and keeps that process pinned for later rechecks.
//! - [`ProfileObject`] reads a user profile file or directory's type, owner
//!   and DACL from one handle to the object itself, and can restrict it to
//!   the current user; [`protect_for_current_user`] and
//!   [`unprotect_for_current_user`] write and open the earlier
//!   user-scoped DPAPI format, and [`current_user_profile_loaded`] reports
//!   whether the user's registry hive is loaded.
//!
//! Absence, unreadable state, an oversized file and a security refusal are
//! always reported as different [`ErrorKind`]s. No raw handle or pointer
//! appears in the public API. On other platforms the crate compiles to
//! [`Error`], [`ErrorKind`], [`Zeroizing`] and the plain [`ObjectSecurity`]
//! values alone.
mod access;
mod error;
pub use access::{AccessEntry, ObjectSecurity, Principal};
pub use error::{Error, ErrorKind};
pub use zeroize::Zeroizing;

#[cfg(windows)]
mod nt;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod profile;
#[cfg(windows)]
mod security;
#[cfg(windows)]
mod state_dir;
#[cfg(windows)]
mod volume;

#[cfg(windows)]
pub use pipe::{VerifiedPipeServer, connect_pipe, verify_connected_pipe};
#[cfg(windows)]
pub use process::{SelfProcessObservation, observe_self_process};
#[cfg(windows)]
pub use profile::{
    ProfileObject, current_user_profile_loaded, protect_for_current_user,
    unprotect_for_current_user,
};
#[cfg(windows)]
pub use state_dir::PrivateStateDir;
