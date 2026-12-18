//! Fixed, bounded Windows protection operations, done in this process through
//! the vendored native adapter: no helper process, and no secret or path
//! leaves it. Refusals carry a fixed code and numeric facts, never OS text.
//! Copyright 2025 OpenAI.
//! Apache-2.0; Modified by Grapt. See licenses/openai-codex/.
use std::{io, path::Path};

use se_windows_ipc_client::{self as native, ObjectSecurity, ProfileObject};

use super::refusal::{windows_refusal, WindowsFailure};
use super::windows_policy::{foreign_grant, private};

const INPUT_BYTES: usize = 64 * 1024;
const ERROR_ACCESS_DENIED: i32 = 5;

/// A refusal's fixed code and the failed native call's error code, if any.
type Refused = (&'static str, Option<i32>);

pub(super) fn run(operation: &str, bytes: &[u8]) -> io::Result<Vec<u8>> {
    if bytes.len() > INPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "profile protection input exceeds its byte bound",
        ));
    }
    let operation = match operation {
        // Opens credentials DPAPI sealed before the keystore envelope.
        "open" => {
            let mut opened = native::unprotect_for_current_user(bytes)
                .map_err(|error| refuse(("open", error.raw_os_error())))?;
            return Ok(std::mem::take(&mut *opened));
        }
        "file-owner" | "file-check" | "file-private-check" | "directory" | "directory-check" => {
            operation
        }
        _ => return Err(refuse(("operation", None))),
    };
    let path = std::str::from_utf8(bytes).map_err(|_| refuse(("request", None)))?;
    check(Path::new(path), operation).map_err(refuse)?;
    Ok(Vec::new())
}

/// One file or directory check, read from a single handle to the object.
/// Only `file-owner` and `directory` change it, and only when it is not
/// already private.
fn check(path: &Path, operation: &str) -> Result<(), Refused> {
    let directory = operation.starts_with("directory");
    let repairs = matches!(operation, "file-owner" | "directory");
    let object = ProfileObject::open(path).map_err(|error| {
        let code = error.raw_os_error();
        let stage = if code == Some(ERROR_ACCESS_DENIED) {
            "acl-read"
        } else {
            "type"
        };
        (stage, code)
    })?;
    if object.is_reparse_point()
        || object.is_directory() != directory
        || (operation == "file-private-check" && object.link_count() > 1)
    {
        return Err(("type", None));
    }
    let read = |object: &ProfileObject| -> Result<ObjectSecurity, Refused> {
        object
            .security()
            .map_err(|error| ("acl-read", error.raw_os_error()))
    };
    let mut current = read(&object)?;
    // An elevated token's new objects belong to its default owner; only the
    // repairing operations normalize that owner, and every check is strict.
    if !current.owner_is_user && !(repairs && current.owner_is_token_owner) {
        return Err(("owner", None));
    }
    // A private object is never rewritten: a second protected write can need
    // more than a standard token holds.
    if repairs && !private(&current, directory) {
        object
            .restrict(path, !current.owner_is_user, directory)
            .map_err(|error| ("acl-write", error.raw_os_error()))?;
        current = read(&object)?;
    }
    if (repairs || directory) && !private(&current, directory) {
        return Err(("verification", None));
    }
    if directory {
        return Ok(());
    }
    if !current.owner_is_user {
        return Err(("owner", None));
    }
    if foreign_grant(&current, operation == "file-private-check") {
        return Err(("foreign-write", None));
    }
    Ok(())
}

/// Observe the profile hive for every refusal; a failed observation leaves it
/// unavailable and never replaces the refusal.
fn refuse((code, os_code): Refused) -> io::Error {
    windows_refusal(
        code,
        WindowsFailure::observed(os_code, native::current_user_profile_loaded()),
    )
}
