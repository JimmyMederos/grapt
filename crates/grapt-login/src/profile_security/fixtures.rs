//! Test-only credentials in the formats real accounts hold: a DPAPI envelope
//! sealed by Windows itself, and a keystore envelope naming a key the
//! keystore never held.
use super::{entropy, envelope};
use std::io;

/// `plaintext` sealed with CurrentUser DPAPI, in the earlier envelope.
#[cfg(windows)]
pub(crate) fn dpapi_sealed(plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let blob = se_windows_ipc_client::protect_for_current_user(plaintext)
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok([super::DPAPI_ENVELOPE, &blob].concat())
}

/// `plaintext` sealed in the keystore envelope under a fresh key identity
/// that was never stored, as a credential reads after its key is deleted.
pub(crate) fn sealed_with_missing_key(plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let mut id = [0; envelope::ID_BYTES];
    entropy::fill(&mut id)?;
    let mut nonce = [0; envelope::NONCE_BYTES];
    entropy::fill(&mut nonce)?;
    envelope::seal(&id, &[0; envelope::KEY_BYTES], nonce, plaintext)
}
