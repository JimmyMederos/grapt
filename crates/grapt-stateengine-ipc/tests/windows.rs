//! The Windows checks this client makes of itself and of a state directory,
//! against the real operating system.
#![cfg(windows)]
use grapt_stateengine_ipc::wire::StartIdentity;
use grapt_stateengine_ipc::{discover, observe_self, verify_binary, IpcError, Principal};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const MAX_IMAGE: u64 = 1 << 32;

#[test]
fn this_client_observes_its_own_account_birth_and_image() -> TestResult {
    let binding = observe_self(MAX_IMAGE)?;
    assert!(matches!(&binding.principal, Principal::Windows(sid) if sid.starts_with("S-1-")));
    assert_eq!(binding.pid, std::process::id());
    assert!(matches!(
        binding.started,
        StartIdentity::Windows { creation_filetime } if creation_filetime > 0
    ));
    verify_binary(&std::env::current_exe()?, &binding.image_sha256, MAX_IMAGE)?;
    Ok(())
}

#[test]
fn a_state_directory_others_may_reach_is_refused() -> TestResult {
    let binding = observe_self(MAX_IMAGE)?;
    // An ordinary directory inherits its parent's access list: not private.
    let state = tempfile::tempdir()?;
    std::fs::write(state.path().join("endpoint.json"), b"{}")?;
    let refused = discover(state.path(), &binding.principal);
    assert!(matches!(refused, Err(IpcError::Endpoint(_))), "{refused:?}");
    Ok(())
}

#[test]
fn a_principal_other_than_this_account_is_refused() -> TestResult {
    // The local system account: never the account a test runs as.
    let other = Principal::Windows("S-1-5-18".into());
    let state = tempfile::tempdir()?;
    let refused = discover(state.path(), &other);
    assert!(
        matches!(&refused, Err(IpcError::Endpoint(reason)) if reason.to_string().contains("not this process's account")),
        "{refused:?}"
    );
    Ok(())
}
