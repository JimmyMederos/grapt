//! The existing sign-in writer, shared by the credential storage owner.
use std::{
    io::{self, Write},
    path::Path,
};

/// Atomically publish one bounded vault entry. The caller holds its storage lock
/// and recovers the fixed staging slot before retrying after interruption.
pub fn replace_private_file(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    write(directory, name, &format!(".{name}.new"), bytes)
}

/// Publish a private snapshot with its own staging name, even after an interruption.
pub fn replace_private_snapshot(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut nonce = [0; 16];
    super::entropy::fill(&mut nonce)?;
    write(
        directory,
        name,
        &format!(".{name}.{:032x}.new", u128::from_ne_bytes(nonce)),
        bytes,
    )
}

pub(crate) fn replace_sign_in_file(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    write(
        directory,
        name,
        &format!(".{name}.{}.new", std::process::id()),
        bytes,
    )
}

fn write(directory: &Path, name: &str, staged: &str, bytes: &[u8]) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('.')
        || name.contains("..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid private file name",
        ));
    }
    #[cfg(windows)]
    super::protect_directory(directory)?;
    let temporary = directory.join(staged);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    let written = super::protect_new_private_file(&temporary, &file)
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    rename_staged(&temporary, &directory.join(name)).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })?;
    // Matches the sign-in owner's existing best-effort directory sync. Vault
    // mutations additionally require a supported platform's directory sync.
    if let Ok(file) = std::fs::File::open(directory) {
        let _ = file.sync_all();
    }
    Ok(())
}

// Private readers on Windows intentionally deny delete sharing while verifying
// their handles. Retry publication with the same already-synced bytes.
fn rename_staged(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    for _ in 0..40 {
        match std::fs::rename(source, destination) {
            Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            result => return result,
        }
    }
    std::fs::rename(source, destination)
}
