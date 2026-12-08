//! First-run setup and explicit account import use the same profile owners.
mod import;
mod model_check;
pub(crate) use import::initialize as initialize_profile;
pub(crate) use import::initialize_empty as initialize_empty_profile;
pub(crate) use model_check::{check as check_chatgpt_models, ModelCheckError};
use std::io::{Read, Write};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub(super) enum ProfileFileError {
    #[error("{what} metadata unreadable: {source}")]
    Metadata {
        what: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("{0} must be a regular file")]
    NotRegular(&'static str),
    #[error("{0} exceeds its read bound")]
    SizeBound(&'static str),
    #[error("{what} unreadable: {source}")]
    Read {
        what: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("{0} byte bound exceeded")]
    ByteBound(&'static str),
    #[error("profile credential protection failed: {}", grapt_login::profile_security::failure_diagnostic(.0))]
    ProtectCredential(#[source] std::io::Error),
    #[error("local profile file creation: {0}")]
    Create(#[source] std::io::Error),
    #[error("local profile file write: {0}")]
    Write(#[source] std::io::Error),
    #[error("{0}")]
    ExecutableRead(#[source] std::io::Error),
    #[error("executable fingerprint size bound exceeded")]
    ExecutableSize,
    #[error("executable changed during fingerprinting")]
    ExecutableChanged,
}

impl From<ProfileFileError> for String {
    fn from(error: ProfileFileError) -> Self {
        error.to_string()
    }
}

pub(super) fn read_bounded_regular_file(
    path: &Path,
    what: &'static str,
    limit: usize,
) -> Result<Vec<u8>, ProfileFileError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| ProfileFileError::Metadata {
        what,
        source: error,
    })?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(ProfileFileError::NotRegular(what));
    }
    if metadata.len() > limit as u64 {
        return Err(ProfileFileError::SizeBound(what));
    }
    let file = std::fs::File::open(path).map_err(|error| ProfileFileError::Read {
        what,
        source: error,
    })?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ProfileFileError::Read {
            what,
            source: error,
        })?;
    if bytes.len() > limit {
        return Err(ProfileFileError::ByteBound(what));
    }
    Ok(bytes)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), ProfileFileError> {
    let protected;
    let bytes = if path
        .extension()
        .is_some_and(|extension| extension == "credential")
        && path
            .file_name()
            .is_some_and(|name| name != "basic.credential")
    {
        protected = grapt_login::profile_security::seal_for(bytes, path)
            .map_err(ProfileFileError::ProtectCredential)?;
        protected.as_slice()
    } else {
        bytes
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(ProfileFileError::Create)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(ProfileFileError::Write)
}

fn executable_build() -> Result<String, ProfileFileError> {
    const MAX_EXECUTABLE_BYTES: u64 = 1024 * 1024 * 1024;
    let path = std::env::current_exe().map_err(ProfileFileError::ExecutableRead)?;
    let mut file = std::fs::File::open(path).map_err(ProfileFileError::ExecutableRead)?;
    let length = file
        .metadata()
        .map_err(ProfileFileError::ExecutableRead)?
        .len();
    if length == 0 || length > MAX_EXECUTABLE_BYTES {
        return Err(ProfileFileError::ExecutableSize);
    }
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0_u8; 64 * 1024];
    let mut read = 0_u64;
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(ProfileFileError::ExecutableRead)?;
        if count == 0 {
            break;
        }
        read += count as u64;
        if read > length {
            return Err(ProfileFileError::ExecutableChanged);
        }
        digest.update(&buffer[..count]);
    }
    if read != length {
        return Err(ProfileFileError::ExecutableChanged);
    }
    let digest = digest.finish();
    let hex: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("sha256:{hex}"))
}
