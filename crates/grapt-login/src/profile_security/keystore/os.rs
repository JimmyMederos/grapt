//! Keys in the operating system's keystore, reached through `keyring-core`
//! and the native store of each system.
use keyring_core::api::CredentialStoreApi;
use std::io;
use zeroize::Zeroizing;

/// The service every production key entry is stored under.
pub(super) const SERVICE: &str = "grapt-credential-key";
/// Windows tests that configured a test keystore keep keys in the real
/// Credential Manager, under a service no production entry uses.
#[cfg(all(windows, any(test, feature = "loopback-testkit")))]
pub(super) const TEST_SERVICE: &str = "grapt-credential-key-test";

/// The secret stored under `name`, or `None` when there is no such entry.
pub(super) fn get(service: &str, name: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    match entry(service, name)?.get_secret() {
        Ok(secret) => Ok(Some(Zeroizing::new(secret))),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(error) => Err(refused(error)),
    }
}

/// Store `secret` under `name`.
pub(super) fn set(service: &str, name: &str, secret: &[u8]) -> io::Result<()> {
    entry(service, name)?.set_secret(secret).map_err(refused)
}

fn entry(service: &str, name: &str) -> io::Result<keyring_core::Entry> {
    #[cfg(target_os = "linux")]
    check_bus(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").as_deref())?;
    native(service, name).map_err(refused)
}

/// The store's modifiers for every Secret Service item. Stored keys are found
/// by `service`, `username` and `target`, and `target` is only among those
/// attributes when it is named here.
#[cfg(target_os = "linux")]
const ITEM: [(&str, &str); 2] = [("target", "default"), ("secret-content-type", "text/plain")];

/// The Secret Service item of `service` and `name` in the default collection.
#[cfg(target_os = "linux")]
fn native(service: &str, name: &str) -> keyring_core::Result<keyring_core::Entry> {
    zbus_secret_service_keyring_store::Store::new()?.build(service, name, Some(&ITEM.into()))
}

/// The generic credential whose target name is `{name}.{service}`.
#[cfg(windows)]
fn native(service: &str, name: &str) -> keyring_core::Result<keyring_core::Entry> {
    windows_native_keyring_store::Store::new()?.build(service, name, None)
}

/// The generic password of `service` and account `name` in the login keychain.
#[cfg(target_os = "macos")]
fn native(service: &str, name: &str) -> keyring_core::Result<keyring_core::Entry> {
    apple_native_keyring_store::keychain::Store::new()?.build(service, name, None)
}

/// A set but malformed session bus address refuses before the keystore is
/// tried, so no other bus is ever used in its place.
#[cfg(target_os = "linux")]
fn check_bus(configured: Option<&std::ffi::OsStr>) -> io::Result<()> {
    let malformed = configured.is_some_and(|value| {
        value
            .to_str()
            .is_none_or(|text| text.parse::<zbus::Address>().is_err())
    });
    if malformed {
        return Err(super::bus_refused(super::BusRefusal::Malformed));
    }
    Ok(())
}

/// A keystore that is not there at all is unavailable. Every other failure,
/// including a locked keystore, a dismissed prompt or a read-only keychain,
/// is a refusal: a credential is then never stored another way.
fn refused(error: keyring_core::Error) -> io::Error {
    #[cfg(target_os = "linux")]
    let configured = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
    #[cfg(target_os = "linux")]
    return classify(error, configured.as_deref());
    #[cfg(not(target_os = "linux"))]
    classify(error)
}

/// Linux: `configured` is `DBUS_SESSION_BUS_ADDRESS`. A bus the user named
/// explicitly is never absence: if it cannot be reached, that is a refusal
/// naming the address to check.
#[cfg(target_os = "linux")]
fn classify(error: keyring_core::Error, configured: Option<&std::ffi::OsStr>) -> io::Error {
    if configured.is_some() {
        return super::bus_refused(super::BusRefusal::Unreachable);
    }
    unavailable_or_refused(error)
}

#[cfg(not(target_os = "linux"))]
fn classify(error: keyring_core::Error) -> io::Error {
    unavailable_or_refused(error)
}

fn unavailable_or_refused(error: keyring_core::Error) -> io::Error {
    if absent(&error) {
        super::unavailable(format!("no system keystore is present: {error}"))
    } else {
        io::Error::other(format!(
            "the system keystore refused: {error}; unlock it or approve its prompt, then try \
             again"
        ))
    }
}

/// No D-Bus session, or no Secret Service on it. A bus socket that is there
/// but does not answer is a refusal.
#[cfg(target_os = "linux")]
fn absent(error: &keyring_core::Error) -> bool {
    let no_service = |error: &zbus::fdo::Error| {
        matches!(
            error,
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
        )
    };
    let keyring_core::Error::PlatformFailure(inner) = error else {
        return false;
    };
    match inner.downcast_ref::<secret_service::Error>() {
        Some(secret_service::Error::Unavailable) => true,
        Some(secret_service::Error::ZbusFdo(error)) => no_service(error),
        Some(secret_service::Error::Zbus(zbus::Error::FDO(error))) => no_service(error),
        Some(secret_service::Error::Zbus(zbus::Error::Connection(error, _))) => {
            error.kind() == io::ErrorKind::NotFound
        }
        _ => false,
    }
}

/// No keychain at all: `errSecNotAvailable` or `errSecNoSuchKeychain`.
#[cfg(target_os = "macos")]
fn absent(error: &keyring_core::Error) -> bool {
    let keyring_core::Error::NoStorageAccess(inner) = error else {
        return false;
    };
    inner
        .downcast_ref::<security_framework::base::Error>()
        .is_some_and(|error| matches!(error.code(), -25291 | -25294))
}

/// Credential Manager is part of Windows; any failure is a refusal.
#[cfg(windows)]
fn absent(_error: &keyring_core::Error) -> bool {
    false
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Changing either would lose sight of keys already stored, or store new
    /// ones differently.
    #[test]
    fn stored_items_keep_their_target_and_content_type() {
        let item = std::collections::HashMap::from(ITEM);
        assert_eq!(item.get("target"), Some(&"default"));
        assert_eq!(item.get("secret-content-type"), Some(&"text/plain"));
    }

    #[test]
    fn only_an_absent_secret_service_is_unavailable() {
        let unavailable = |error| super::super::is_unavailable(&classify(error, None));
        let failure = |error| keyring_core::Error::PlatformFailure(Box::new(error));
        let no_access = |error| keyring_core::Error::NoStorageAccess(Box::new(error));
        assert!(unavailable(failure(secret_service::Error::Unavailable)));
        assert!(unavailable(failure(secret_service::Error::ZbusFdo(
            zbus::fdo::Error::ServiceUnknown("org.freedesktop.secrets".into())
        ))));
        assert!(unavailable(failure(secret_service::Error::Zbus(
            zbus::fdo::Error::NameHasNoOwner("org.freedesktop.secrets".into()).into()
        ))));
        assert!(!unavailable(failure(
            secret_service::Error::PromptDisconnected
        )));
        assert!(!unavailable(no_access(secret_service::Error::Locked)));
        assert!(!unavailable(no_access(secret_service::Error::Prompt)));
        assert!(!unavailable(no_access(secret_service::Error::NoResult)));
        assert!(!unavailable(failure(secret_service::Error::ZbusFdo(
            zbus::fdo::Error::AccessDenied("refused".into())
        ))));
        assert!(!unavailable(keyring_core::Error::NoStorageAccess(
            "an unrecognised refusal".into()
        )));
    }

    /// A bus socket that does not exist is no session bus at all; one that is
    /// there but does not answer is a refusal. Both errors come from `zbus`.
    #[test]
    fn a_missing_bus_socket_is_unavailable_and_a_dead_one_refuses() -> io::Result<()> {
        let unavailable = |path: &std::path::Path| {
            let address = format!("unix:path={}", path.display());
            let bus = zbus::connection::Builder::address(address.as_str());
            let connected = zbus::block_on(bus.build());
            connected.err().map(|error| {
                let error = Box::new(secret_service::Error::Zbus(error));
                let error = keyring_core::Error::PlatformFailure(error);
                super::super::is_unavailable(&classify(error, None))
            })
        };
        let root = crate::tmp_guard::Dir::new("dead-bus")?;
        let socket = root.join("bus");
        assert_eq!(unavailable(&socket), Some(true));
        drop(std::os::unix::net::UnixListener::bind(&socket)?);
        assert_eq!(unavailable(&socket), Some(false));
        Ok(())
    }

    /// A malformed address refuses before the keystore is tried, and an
    /// explicitly named bus that fails is never taken for absence.
    #[test]
    fn an_explicit_session_bus_address_never_falls_back() {
        for malformed in ["not-a-bus-address", "unix:path"] {
            let refused = check_bus(Some(malformed.as_ref())).err();
            let refusal = refused.and_then(|error| super::super::bus_refusal(&error));
            assert_eq!(refusal, Some(super::super::BusRefusal::Malformed));
        }
        assert!(check_bus(Some("unix:path=/nonexistent/grapt-bus".as_ref())).is_ok());
        assert!(check_bus(None).is_ok());
        let absent =
            || keyring_core::Error::PlatformFailure(Box::new(secret_service::Error::Unavailable));
        let configured = Some("tcp:host=localhost,port=1".as_ref());
        assert_eq!(
            super::super::bus_refusal(&classify(absent(), configured)),
            Some(super::super::BusRefusal::Unreachable)
        );
        assert!(super::super::is_unavailable(&classify(absent(), None)));
    }
}
