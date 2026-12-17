//! A profile with no running service is offered to the host first, and the
//! host's refusal stands once no other command's service appears.
use std::sync::{Arc, Mutex};

use super::{profile_service, profile_service_detached};
use crate::host::{CliHost, Host, HostFuture, ServiceStart, StartPurpose};
use crate::HostFailure;
use crate::{ApiClient, CliLimits, ExitClass};

/// Records each start and refuses it.
#[derive(Default)]
struct Refusing(Mutex<Vec<ServiceStart>>);

impl CliHost for Refusing {
    fn start_service<'a>(
        &'a self,
        start: &'a ServiceStart,
    ) -> Option<HostFuture<'a, Result<ApiClient, HostFailure>>> {
        if let Ok(mut starts) = self.0.lock() {
            starts.push(start.clone());
        }
        Some(Box::pin(async {
            Err(HostFailure {
                class: ExitClass::Authentication,
                message: "the host refused".to_owned(),
            })
        }))
    }
}

#[tokio::test]
async fn a_cold_default_profile_is_offered_to_the_host() -> Result<(), Box<dyn std::error::Error>> {
    let root = crate::testfs::ScratchDir::new("cold-profile")?;
    let host = Arc::new(Refusing::default());
    let refused = profile_service(
        root.to_path_buf(),
        CliLimits::production(),
        &Host::embedded(host.clone()),
    )
    .await;
    let refusal = refused.err().ok_or("the host refusal was lost")?;
    assert_eq!(refusal.exit_class(), ExitClass::Authentication);
    assert_eq!(refusal.to_string(), "the host refused");
    let starts = host.0.lock().map_err(|_| "starts")?;
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].root, root.to_path_buf());
    assert_eq!(starts[0].product, None);
    assert_eq!(starts[0].purpose, StartPurpose::Command);
    Ok(())
}

#[tokio::test]
async fn detached_default_profile_falls_back_when_host_has_no_product_binary(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = crate::testfs::ScratchDir::new("detached-fallback")?;
    let host = Arc::new(Refusing::default());
    let refused = profile_service_detached(
        root.to_path_buf(),
        CliLimits::production(),
        &Host::embedded(host.clone()),
    )
    .await;
    let refusal = refused.err().ok_or("the host refusal was lost")?;
    assert_eq!(refusal.exit_class(), ExitClass::Authentication);
    assert_eq!(host.0.lock().map_err(|_| "starts")?.len(), 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn detached_default_profile_spawns_service_owner_when_host_provides_binary(
) -> Result<(), Box<dyn std::error::Error>> {
    struct BinaryHost {
        binary: std::path::PathBuf,
        starts: Mutex<Vec<ServiceStart>>,
    }

    impl CliHost for BinaryHost {
        fn start_service<'a>(
            &'a self,
            start: &'a ServiceStart,
        ) -> Option<HostFuture<'a, Result<ApiClient, HostFailure>>> {
            if let Ok(mut starts) = self.starts.lock() {
                starts.push(start.clone());
            }
            Some(Box::pin(async {
                Err(HostFailure {
                    class: ExitClass::Authentication,
                    message: "should not invoke in-process start_service".to_owned(),
                })
            }))
        }

        fn product_binary(&self) -> Option<std::path::PathBuf> {
            Some(self.binary.clone())
        }
    }

    let root = crate::testfs::ScratchDir::new("detached-owner")?;
    let product = root.join("product");
    crate::testfs::write_executable(
        &product,
        b"#!/bin/sh\necho detached-acp-owner >&2\nexit 4\n",
    )?;
    let host = Arc::new(BinaryHost {
        binary: product,
        starts: Mutex::new(Vec::new()),
    });
    let outcome = profile_service_detached(
        root.to_path_buf(),
        CliLimits::production(),
        &Host::embedded(host.clone()),
    )
    .await;
    let failure = outcome.err().ok_or("stub product must fail")?;
    assert_eq!(failure.exit_class(), ExitClass::Child);
    assert!(failure.to_string().contains("exit status: 4"), "{failure}");
    assert!(
        host.starts.lock().map_err(|_| "starts")?.is_empty(),
        "detached launch must bypass embedded start_service"
    );
    let log = std::fs::read(root.join("logs/server.log"))?;
    assert_eq!(log, b"detached-acp-owner\n");
    Ok(())
}
