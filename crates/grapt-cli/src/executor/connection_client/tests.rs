//! A profile with no running service is offered to the host first, and the
//! host's refusal stands once no other command's service appears.
use std::sync::{Arc, Mutex};

use super::profile_service;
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
