//! Detached release signature: what admits a package from outside on Linux.
//!
//! ELF binaries have no Authenticode counterpart, so a Linux release is signed
//! as a whole. `release-manifest.sig` holds the raw 64-byte Ed25519 signature
//! of the exact `release-manifest.json` bytes, and that manifest carries the
//! digest of every file `Package` verified and will install.
//!
//! The key is never read from the package: it is compiled in from
//! `GRAPT_LINUX_RELEASE_KEY` or given as `--release-key`. Versions already in
//! the user-owned prefix were admitted here once, so revert, prune and staging
//! keep checking their digests without needing the signature again.

use std::cmp::Ordering;
use std::path::Path;

use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;

use super::{
    error::{InstallFileError, PackageError, ReleaseSignatureError},
    io,
    package::Package,
    InstallationError,
};

pub(super) const SIGNATURE: &str = "release-manifest.sig";
const SIGNATURE_BYTES: u64 = 64;
const KEY_BYTES: usize = 32;

/// Who may vouch for a package from outside the prefix.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Trust {
    Key([u8; KEY_BYTES]),
    /// The user named an unsigned local build explicitly.
    Unsigned,
}

/// The manifest fields only a signature makes meaningful.
#[derive(Deserialize)]
struct Release {
    release_version: Option<String>,
    guide_sha256: Option<String>,
}

impl Release {
    fn read(package: &Package) -> Result<Self, InstallationError> {
        serde_json::from_slice(&package.manifest)
            .map_err(PackageError::decode("release-manifest.json"))
            .map_err(InstallationError::from)
    }
}

impl Trust {
    /// The key embedded when this binary was built. An empty value is present
    /// and malformed, so a build whose key variable was unset by mistake
    /// refuses updates instead of running unpinned.
    pub(super) fn embedded() -> Option<&'static str> {
        option_env!("GRAPT_LINUX_RELEASE_KEY")
    }

    pub(super) fn resolve(
        embedded: Option<&str>,
        given: Option<&str>,
        allow_unsigned: bool,
    ) -> Result<Self, ReleaseSignatureError> {
        let embedded = embedded
            .map(|text| key(text).ok_or(ReleaseSignatureError::MalformedEmbeddedKey))
            .transpose()?;
        let given = given
            .map(|text| key(text).ok_or(ReleaseSignatureError::MalformedKey))
            .transpose()?;
        match (embedded, given) {
            (Some(embedded), Some(given)) if embedded != given => {
                Err(ReleaseSignatureError::KeyDiffersEmbedded)
            }
            (Some(_), _) | (_, Some(_)) if allow_unsigned => {
                Err(ReleaseSignatureError::UnsignedRefused)
            }
            (Some(trusted), _) | (None, Some(trusted)) => Ok(Self::Key(trusted)),
            (None, None) if allow_unsigned => Ok(Self::Unsigned),
            (None, None) => Err(ReleaseSignatureError::NoTrustedKey),
        }
    }

    /// Check the signature of the manifest bytes just read from `root`, before
    /// they are parsed or the files they declare are hashed.
    pub(super) fn vouch(&self, root: &Path, manifest: &[u8]) -> Result<(), InstallationError> {
        let Self::Key(trusted) = self else {
            return Ok(());
        };
        let signature =
            io::read(&root.join(SIGNATURE), SIGNATURE_BYTES).map_err(|error| match error {
                InstallationError::InstallFile(InstallFileError::InspectInput(source))
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    ReleaseSignatureError::Missing.into()
                }
                InstallationError::InstallFile(InstallFileError::InputTooLarge) => {
                    ReleaseSignatureError::Invalid.into()
                }
                other => other,
            })?;
        UnparsedPublicKey::new(&ED25519, trusted)
            .verify(manifest, &signature)
            .map_err(|_unspecified| ReleaseSignatureError::Invalid.into())
    }

    /// Admit a vouched-for, digest-verified package before anything is staged.
    pub(super) fn admit(
        &self,
        package: &Package,
        installed: Option<&Package>,
    ) -> Result<(), InstallationError> {
        if *self == Self::Unsigned {
            return Ok(());
        }
        let release = Release::read(package)?;
        // Every other installed file is already bound to a manifest digest.
        let guide = package
            .inputs
            .iter()
            .find(|input| input.relative == Path::new("QUICKSTART.md"));
        match (guide, &release.guide_sha256) {
            (None, None) => {}
            (Some(guide), Some(attested)) if guide.sha256.eq_ignore_ascii_case(attested) => {}
            _ => return Err(ReleaseSignatureError::GuideDiffers.into()),
        }
        let candidate = release.release_version.unwrap_or_default();
        let order =
            version(&candidate).ok_or(ReleaseSignatureError::MalformedVersion("signed package"))?;
        let Some(current) = installed else {
            return Ok(());
        };
        let Some(installed) = Release::read(current)?.release_version else {
            return Ok(());
        };
        let floor =
            version(&installed).ok_or(ReleaseSignatureError::MalformedVersion("installed"))?;
        // A replayed release still carries a valid signature. Two builds of one
        // version have no order, so neither may replace the other.
        match order.cmp(&floor) {
            Ordering::Greater => Ok(()),
            Ordering::Equal if package.commit == current.commit => Ok(()),
            Ordering::Equal => Err(ReleaseSignatureError::SameVersion(candidate).into()),
            Ordering::Less => Err(ReleaseSignatureError::Older {
                candidate,
                installed,
            }
            .into()),
        }
    }
}

fn key(text: &str) -> Option<[u8; KEY_BYTES]> {
    let digits = text
        .chars()
        .map(|digit| {
            digit
                .to_digit(16)
                .and_then(|value| u8::try_from(value).ok())
        })
        .collect::<Option<Vec<_>>>()?;
    let bytes = digits
        .chunks(2)
        .map(|pair| match pair {
            [high, low] => Some(high << 4 | low),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    bytes.try_into().ok()
}

fn version(text: &str) -> Option<[u64; 3]> {
    let parts = text
        .split('.')
        .map(|part| {
            part.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| part.parse().ok())?
        })
        .collect::<Option<Vec<u64>>>()?;
    parts.try_into().ok()
}
