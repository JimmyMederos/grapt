//! Live Authenticode verification bound to the exact package bytes.

use crate::installation::{error::PackageError, InstallationError};
use serde::Deserialize;
use std::path::Path;

use super::{fingerprint, io, windows_reader};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Signature {
    status: String,
    pub(super) signer: Option<String>,
}

pub(super) fn read(path: &Path) -> Result<Signature, InstallationError> {
    let script = "$ErrorActionPreference = 'Stop'; \
         [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $s = Microsoft.PowerShell.Security\\Get-AuthenticodeSignature -LiteralPath $env:GRAPT_SECURITY_PATH; \
         [pscustomobject]@{status = $s.Status.ToString(); \
         signer = if ($s.SignerCertificate) { $s.SignerCertificate.Subject } else { $null } \
         } | ConvertTo-Json -Compress";
    let raw = windows_reader::powershell(script, path)?;
    if raw.len() > 16 * 1024 {
        return Err(PackageError::Package("signature verifier output exceeds its bound").into());
    }
    let signature: Signature = serde_json::from_slice(&raw)
        .map_err(PackageError::SignatureVerifierReturnedMalformedOutput)?;
    if signature.status != "Valid" || signature.signer.as_deref().is_none_or(str::is_empty) {
        return Err(PackageError::SignatureInvalid(signature.status).into());
    }
    Ok(signature)
}

/// Verify `path` has a live `Valid` Authenticode signature whose subject equals
/// `expected_publisher` (anchored out-of-band by `PublisherPolicy`, never solely
/// from an untrusted incoming `release-manifest.json`), bound to `(sha, bytes)`.
pub(super) fn verify(
    path: &Path,
    expected_publisher: &str,
    sha: &str,
    bytes: u64,
) -> Result<(), InstallationError> {
    // Deny writes and deletion while both hashing and Authenticode use this name.
    // A pre-existing writer also prevents acquiring this reader.
    let _immutable = io::immutable_regular(path)?;
    let (actual, length, _, stamp) = fingerprint::fingerprint(path, bytes)?;
    if !actual.eq_ignore_ascii_case(sha) || length != bytes {
        return Err(PackageError::SignedBinaryDiffersAttestedBytes.into());
    }
    if read(path)?.signer.as_deref() != Some(expected_publisher) {
        return Err(PackageError::SignatureSignerDiffersDeclaredPublisher.into());
    }
    stamp.recheck(path)
}

const AUTHENTICODE_EXTENSIONS: &[&str] = &[
    "exe", "dll", "com", "node", "ocx", "scr", "msi", "msp", "cpl", "sys", "pyd", "ps1", "psm1",
    "psd1", "ps1xml", "vbs", "vbe", "wsf", "wsh", "bat", "cmd", "js", "jse", "cjs", "mjs",
];

fn is_authenticode_asset(path: &Path) -> bool {
    if path == Path::new("plugin-bridge/index.mjs") {
        // Bound at launch time against the compile-time SHA-256 of
        // `packages/plugin-bridge/index.mjs` embedded in the signed binary.
        return false;
    }
    path.extension().is_some_and(|extension| {
        let ext = extension.to_string_lossy();
        AUTHENTICODE_EXTENSIONS
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
    })
}

/// On Windows, every bundled executable or script in a signed package must
/// carry a valid Authenticode signature from the policy-anchored publisher.
pub(super) fn verify_bundled(
    root: &Path,
    relative_path: &Path,
    expected_publisher: Option<&str>,
    sha: &str,
    bytes: u64,
    always_verify: bool,
) -> Result<(), InstallationError> {
    if let Some(expected) = expected_publisher {
        if always_verify || is_authenticode_asset(relative_path) {
            verify(&root.join(relative_path), expected, sha, bytes)?;
        }
    }
    Ok(())
}
