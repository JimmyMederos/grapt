//! First-run profile file I/O, config decoding, legacy capture, and build stamping.

pub mod sign_in;
pub mod staging;

use grapt_config::{
    BoundRefusal, ConfigBounds, ConfigValue, JsoncError, MaxAncestorDepth, MaxDocumentBytes,
    MaxDocumentNodes, MaxDocuments, MaxValueDepth, Spanned,
};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

// Existing clients consume this schema identifier in the initializer receipt.
pub const INIT_PROFILE_SCHEMA: &str = "secode.init-profile.v1";
pub const CONFIG_BYTES: usize = 64 * 1_024;
pub const INVENTORY_BYTES: usize = 16 * 1_024 * 1_024;

#[derive(Debug, thiserror::Error)]
pub enum ProfileFileError {
    #[error("{what} metadata unreadable: {source}")]
    Metadata {
        what: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{0} must be a regular file")]
    NotRegular(&'static str),
    #[error("{0} exceeds its read bound")]
    SizeBound(&'static str),
    #[error("{what} unreadable: {source}")]
    Read {
        what: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{0} byte bound exceeded")]
    ByteBound(&'static str),
    #[error("profile credential protection failed: {}", grapt_login::profile_security::failure_diagnostic(.0))]
    ProtectCredential(#[source] io::Error),
    #[error("local profile file creation: {0}")]
    Create(#[source] io::Error),
    #[error("local profile file write: {0}")]
    Write(#[source] io::Error),
    #[error("{0}")]
    ExecutableRead(#[source] io::Error),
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

/// Read a single non-symlink regular file up to `limit` bytes.
pub fn read_bounded_regular_file(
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
    let file = File::open(path).map_err(|error| ProfileFileError::Read {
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

pub fn write_new(path: &Path, bytes: &[u8]) -> Result<(), ProfileFileError> {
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

pub fn executable_build() -> Result<String, ProfileFileError> {
    const MAX_EXECUTABLE_BYTES: u64 = 1024 * 1024 * 1024;
    let path = std::env::current_exe().map_err(ProfileFileError::ExecutableRead)?;
    let mut file = File::open(path).map_err(ProfileFileError::ExecutableRead)?;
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

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("account model catalog is unreadable: {:?}", .0.kind())]
    ModelCatalogMetadata(#[source] io::Error),
    #[error("account input model-catalog.json is unreadable: {:?}", .0.kind())]
    LegacyCatalogMetadata(#[source] io::Error),
    #[error("account configuration must declare provider")]
    MissingProvider,
    #[error("account configuration must declare a string provider.id")]
    MissingProviderId,
    #[error("local deterministic provider mode was removed")]
    LocalModeRemoved,
    #[error("provider.accounts must be an array")]
    AccountsType,
    #[error("provider.accounts exceeds its supported bound")]
    AccountsBound,
    #[error("each account must name its credential and discovery inputs")]
    MissingAccountInputs,
    #[error("account input must be a supported plain file name")]
    AccountInputName,
    #[error("{0}")]
    CaptureSignIn(#[from] sign_in::SignInImportError),
    #[error("account input {} is missing; supply the explicitly named file", .path.display())]
    MissingInput {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("account input {} is unreadable: {:?}", .path.display(), .source.kind())]
    InputMetadata {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("account input must be a regular file within its supported size bound")]
    InputMetadataBound,
    #[error("account input cannot be read: {:?}", .0.kind())]
    ReadInput(#[source] io::Error),
    #[error("account input exceeds its capture bound")]
    InputReadBound,
    #[error("account credential protection failed: {}", grapt_login::profile_security::failure_diagnostic(.0))]
    OpenCredential(#[source] io::Error),
    #[error("configuration decoding bounds are invalid")]
    DecodeBounds(#[from] BoundRefusal),
    #[error("account configuration is invalid JSONC; repair grapt.jsonc")]
    DecodeConfig(#[from] JsoncError),
    #[error("bootstrap input encoding failed")]
    EncodeBuild(#[source] serde_json::Error),
    #[error("product configuration must be an object")]
    ProductType,
    #[error("account configuration must be an object")]
    AccountType,
    #[error("account configuration must be UTF-8")]
    ConfigEncoding(#[from] std::str::Utf8Error),
    #[error("configuration span is invalid")]
    ConfigSpan,
    #[error("profile configuration exceeds its byte bound")]
    ConfigWriteBound,
}

/// A managed account carries its model catalog when it has one; an absent
/// catalog is an empty capture, never a substitute.
pub fn capture_model_catalog(source: &Path) -> Result<Vec<(String, Vec<u8>)>, CaptureError> {
    match std::fs::symlink_metadata(source.join("model-catalog.json")) {
        Ok(_) => Ok(vec![(
            "model-catalog.json".to_owned(),
            capture_input(&source.join("model-catalog.json"), INVENTORY_BYTES)?,
        )]),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(CaptureError::ModelCatalogMetadata(error)),
    }
}

pub type CapturedLegacy = (Vec<(String, Vec<u8>)>, Option<grapt_login::chatgpt::Tokens>);

pub fn capture_legacy(
    source: &Path,
    parsed: &Spanned<ConfigValue>,
) -> Result<CapturedLegacy, CaptureError> {
    let provider = parsed
        .value()
        .get("provider")
        .ok_or(CaptureError::MissingProvider)?;
    let provider_id = provider
        .value()
        .get("id")
        .and_then(|value| value.value().as_str())
        .ok_or(CaptureError::MissingProviderId)?;
    if provider_id == "deterministic" {
        return Err(CaptureError::LocalModeRemoved);
    }
    let inventory = parsed
        .value()
        .get("catalog")
        .and_then(|catalog| catalog.value().get("source"))
        .is_some();
    let provider_listing = provider
        .value()
        .get("protocol_family")
        .and_then(|value| value.value().as_str())
        .is_some_and(|family| matches!(family, "openai-compatible" | "openai-responses"));
    // A primary whose credential is the user's exported variable
    // (`provider.credential: "env:NAME"`, J01) has no credential file to
    // capture; the platform reads the variable and validates the name.
    let referenced = provider
        .value()
        .get("credential")
        .and_then(|value| value.value().as_str())
        .is_some_and(|value| value.starts_with("env:"));
    let mut files = BTreeSet::new();
    if !referenced {
        files.insert(("provider.credential".to_owned(), 4 * 1_024));
    }
    if inventory {
        files.insert(("model-catalog.json".to_owned(), INVENTORY_BYTES));
    } else if provider_listing {
        // A local provider supplies its own listing without a composed public
        // catalog. Capture optional metadata through the same regular-file
        // and byte checks; unreadable metadata must not become absence.
        match std::fs::symlink_metadata(source.join("model-catalog.json")) {
            Ok(_) => {
                files.insert(("model-catalog.json".to_owned(), INVENTORY_BYTES));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(CaptureError::LegacyCatalogMetadata(error)),
        }
    }
    if inventory || provider_listing {
        files.insert(("account-models.json".to_owned(), INVENTORY_BYTES));
    }
    if let Some(accounts) = provider.value().get("accounts") {
        let accounts = accounts
            .value()
            .as_array()
            .ok_or(CaptureError::AccountsType)?;
        if accounts.len() > 7 {
            return Err(CaptureError::AccountsBound);
        }
        for account in accounts {
            for (field, suffix, maximum) in [
                ("credential", ".credential", 4 * 1_024),
                ("discovery", ".json", INVENTORY_BYTES),
            ] {
                let name = account
                    .value()
                    .get(field)
                    .and_then(|value| value.value().as_str())
                    .ok_or(CaptureError::MissingAccountInputs)?;
                if name.len() > 64
                    || name.starts_with('.')
                    || name.contains("..")
                    || !name.ends_with(suffix)
                    || !name.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
                {
                    return Err(CaptureError::AccountInputName);
                }
                if field == "credential" || inventory || provider_listing {
                    files.insert((name.to_owned(), maximum));
                }
            }
        }
    }
    // Capture only the primary and explicitly configured account inputs. Never
    // enumerate a home/profile directory looking for credentials or databases.
    let mut captured = Vec::with_capacity(files.len());
    for (name, maximum) in files {
        captured.push((name.clone(), capture_input(&source.join(&name), maximum)?));
    }
    let sign_in = sign_in::capture(source, provider, &captured)?;
    Ok((captured, sign_in))
}

pub fn capture_input(path: &Path, maximum: usize) -> Result<Vec<u8>, CaptureError> {
    let credential = path
        .extension()
        .is_some_and(|extension| extension == "credential");
    let stored_maximum = if credential {
        grapt_login::profile_security::stored_bound(maximum)
    } else {
        maximum
    };
    let metadata = std::fs::symlink_metadata(path).map_err(|source| {
        let path = path.to_path_buf();
        if source.kind() == io::ErrorKind::NotFound {
            CaptureError::MissingInput { path, source }
        } else {
            CaptureError::InputMetadata { path, source }
        }
    })?;
    if !metadata.is_file() || metadata.len() > stored_maximum as u64 {
        return Err(CaptureError::InputMetadataBound);
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(stored_maximum as u64 + 1).read_to_end(&mut bytes))
        .map_err(CaptureError::ReadInput)?;
    if bytes.len() > stored_maximum {
        return Err(CaptureError::InputReadBound);
    }
    if credential {
        bytes = grapt_login::profile_security::open(&bytes, maximum)
            .map_err(CaptureError::OpenCredential)?;
    }
    Ok(bytes)
}

pub fn decode_config(raw: &[u8]) -> Result<Spanned<ConfigValue>, CaptureError> {
    let bounds = ConfigBounds::new(
        MaxDocumentBytes::try_new(CONFIG_BYTES)?,
        MaxAncestorDepth::try_new(1)?,
        MaxDocuments::try_new(1)?,
        MaxValueDepth::try_new(16)?,
        MaxDocumentNodes::try_new(4_096)?,
    );
    Ok(grapt_config::decode(raw, bounds)?)
}

/// Replace only this new profile's executable attribution; provider
/// selection and every other configuration byte keep their meaning.
pub fn bootstrap_config(
    raw: &[u8],
    parsed: &Spanned<ConfigValue>,
    build: &str,
) -> Result<Vec<u8>, CaptureError> {
    let encoded = serde_json::to_string(build).map_err(CaptureError::EncodeBuild)?;
    let (start, end, replacement) = if let Some(product) = parsed.value().get("product") {
        if product.value().as_object().is_none() {
            return Err(CaptureError::ProductType);
        }
        match product.value().get("build") {
            Some(old) => (old.span().start(), old.span().end(), encoded),
            None => {
                let at = product.span().start() + 1;
                (at, at, format!("\"build\":{encoded},"))
            }
        }
    } else {
        if parsed.value().as_object().is_none() {
            return Err(CaptureError::AccountType);
        }
        let at = parsed.span().start() + 1;
        (at, at, format!("\"product\":{{\"build\":{encoded}}},"))
    };
    let mut text = std::str::from_utf8(raw)?.to_owned();
    if start > end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return Err(CaptureError::ConfigSpan);
    }
    if text
        .len()
        .saturating_sub(end - start)
        .saturating_add(replacement.len())
        > CONFIG_BYTES
    {
        return Err(CaptureError::ConfigWriteBound);
    }
    text.replace_range(start..end, &replacement);
    Ok(text.into_bytes())
}
