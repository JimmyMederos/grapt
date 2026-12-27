//! Provider sign-in and credential renewal owned independently of clients.
pub mod aws;
pub mod azure;
pub mod chatgpt;
mod https_client;
pub mod key;
mod loopback_callback;
pub mod openrouter;
#[cfg(test)]
#[path = "../../../test-support/test_clock.rs"]
mod test_clock;
#[cfg(test)]
#[path = "../../../test-support/tmp_guard.rs"]
mod tmp_guard;
pub mod profile_files {
    //! Which configuration spelling a profile directory uses and the bounded
    //! regular-file capture shared by profile trust and approved profile loading.
    //!
    //! The names live in `grapt_types::profile_names`; this owns the probe and
    //! unlinked regular-file reader. A profile made before the product rename
    //! keeps its legacy files, and every reader and writer in a profile follows
    //! the spelling chosen here.

    use std::fs::{File, Metadata, OpenOptions};
    use std::io::{self, Read};
    use std::path::Path;

    use grapt_types::profile_names::{choose, Choice, Spelling};

    /// Maximum size of a single captured profile configuration or trust document.
    pub const DOCUMENT_BYTES: usize = 256 * 1024;

    pub const CONFIGURATION: &[&str] = &[
        "grapt.json",
        "grapt.jsonc",
        "service.conf",
        "connections.json",
    ];
    /// The same documents in a profile created before the product rename. Such a
    /// profile is captured, approved and fingerprinted under these names exactly
    /// as it was before, absent names included.
    pub const LEGACY_CONFIGURATION: &[&str] = &[
        "secode.json",  // grapt-rename: keep
        "secode.jsonc", // grapt-rename: keep
        "service.conf",
        "connections.json",
    ];

    /// The document names a profile of this spelling is captured under.
    pub fn configuration_names(spelling: Spelling) -> &'static [&'static str] {
        match spelling {
            Spelling::Current => CONFIGURATION,
            Spelling::Legacy => LEGACY_CONFIGURATION,
        }
    }

    /// Whether `metadata` describes a symbolic link or Windows reparse point.
    pub fn is_linked(metadata: &Metadata) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            metadata.file_attributes() & 0x400 != 0
        }
        #[cfg(not(windows))]
        {
            metadata.file_type().is_symlink()
        }
    }

    /// Structured failure modes for [`read_bounded_unlinked`] so callers keep
    /// their exact diagnostic variants and error sources.
    #[derive(Debug)]
    pub enum ReadBoundedError {
        Inspect(io::Error),
        NotBoundedRegular,
        Io(io::Error),
        Open(io::Error),
        TypeChanged,
        IdentityChanged,
        AuthorityInvalid(io::Error),
        Read(io::Error),
        TooLarge,
    }

    /// Whether caller authority verification runs before or after confirming
    /// that the opened descriptor still matches the pre-open path identity.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum VerifyOrder {
        BeforeIdentity,
        AfterIdentity,
    }

    /// Read an optional bounded, unlinked regular file without following links
    /// or blocking on FIFOs, verifying handle identity across open and running
    /// `verify` on the opened file handle before reading its bytes.
    pub fn read_bounded_unlinked(
        path: &Path,
        order: VerifyOrder,
        verify: impl FnOnce(&Path, &File) -> io::Result<()>,
    ) -> Result<Option<Vec<u8>>, ReadBoundedError> {
        let before = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ReadBoundedError::Inspect(error)),
        };
        if !before.is_file() || is_linked(&before) || before.len() > DOCUMENT_BYTES as u64 {
            return Err(ReadBoundedError::NotBoundedRegular);
        }
        #[cfg(windows)]
        let before_identity = same_file::Handle::from_path(path).map_err(ReadBoundedError::Io)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x0020_0000).share_mode(1);
        }
        let file = options.open(path).map_err(ReadBoundedError::Open)?;
        let opened = file.metadata().map_err(ReadBoundedError::Io)?;
        if !opened.is_file() || is_linked(&opened) {
            return Err(ReadBoundedError::TypeChanged);
        }
        let mut verify = Some(verify);
        if order == VerifyOrder::BeforeIdentity {
            if let Some(check) = verify.take() {
                check(path, &file).map_err(ReadBoundedError::AuthorityInvalid)?;
            }
        }
        #[cfg(windows)]
        if before_identity
            != same_file::Handle::from_file(file.try_clone().map_err(ReadBoundedError::Io)?)
                .map_err(ReadBoundedError::Io)?
        {
            return Err(ReadBoundedError::IdentityChanged);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if before.dev() != opened.dev() || before.ino() != opened.ino() {
                return Err(ReadBoundedError::IdentityChanged);
            }
        }
        if let Some(check) = verify.take() {
            check(path, &file).map_err(ReadBoundedError::AuthorityInvalid)?;
        }
        let mut bytes = Vec::new();
        file.take(DOCUMENT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(ReadBoundedError::Read)?;
        if bytes.len() > DOCUMENT_BYTES {
            return Err(ReadBoundedError::TooLarge);
        }
        Ok(Some(bytes))
    }

    /// The current names when either current configuration file is present, the
    /// legacy names only when neither is and a legacy one is, and the current
    /// names for a profile that has neither. A probe error is returned, never
    /// treated as absence.
    pub fn profile_spelling(profile: &Path) -> io::Result<Choice> {
        let present = |spelling: Spelling| -> io::Result<bool> {
            for name in [spelling.config_json(), spelling.config_jsonc()] {
                match std::fs::symlink_metadata(profile.join(name)) {
                    Ok(_) => return Ok(true),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(false)
        };
        Ok(choose(
            present(Spelling::Current)?,
            present(Spelling::Legacy)?,
        ))
    }
}
pub mod profile_security;
pub mod renewal;
pub mod vault;
pub mod vertex;

pub mod watsonx;
