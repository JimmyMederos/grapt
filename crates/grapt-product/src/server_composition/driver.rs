//! The service owns the prompt driver before and after first connection.
use crate::execution_types::StopReason;
use crate::prompt_driver::PromptDriver;
use crate::stateengine_seat::{WakeTarget, WakeWith};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ServiceDriverError {
    #[error("provider setup owner stopped before activation")]
    SetupStoppedBeforeActivation,
    #[error("{0}")]
    Driver(#[from] crate::prompt_driver::PromptDriverError),
}

pub(crate) enum ServiceDriver {
    Ready(PromptDriver),
    Pending(Pending),
}

/// A service waiting for its first provider connection, holding what it owes
/// the driver that connection brings.
pub(crate) struct Pending {
    driver: tokio::sync::oneshot::Receiver<PromptDriver>,
    principal: Option<grapt_api::SealedPrincipal>,
    seat: Option<tokio::sync::watch::Sender<Option<WakeWith>>>,
}

impl ServiceDriver {
    pub(crate) fn pending(driver: tokio::sync::oneshot::Receiver<PromptDriver>) -> Self {
        Self::Pending(Pending {
            driver,
            principal: None,
            seat: None,
        })
    }

    pub(crate) fn attach_auto_resume_principal(&mut self, principal: grapt_api::SealedPrincipal) {
        match self {
            Self::Ready(driver) => driver.attach_auto_resume_principal(principal),
            Self::Pending(pending) => pending.principal = Some(principal),
        }
    }

    /// What a StateEngine seat wakes Sessions with. A service still waiting
    /// for its first provider connection provides it once that arrives.
    pub(crate) fn seat_wake(&mut self) -> WakeTarget {
        match self {
            Self::Ready(driver) => tokio::sync::watch::channel(driver.seat_wake()).1,
            Self::Pending(pending) => {
                let (seat, target) = tokio::sync::watch::channel(None);
                pending.seat = Some(seat);
                target
            }
        }
    }

    pub(crate) async fn run_until_shutdown(
        &mut self,
        stop: impl std::future::Future<Output = StopReason>,
    ) -> Result<(), ServiceDriverError> {
        tokio::pin!(stop);
        match self {
            Self::Ready(driver) => Ok(driver.run_until_shutdown(stop).await?),
            Self::Pending(pending) => tokio::select! {
                reason = &mut stop => { let _reason = reason; Ok(()) },
                driver = &mut pending.driver => {
                    let mut driver = driver.map_err(|_| ServiceDriverError::SetupStoppedBeforeActivation)?;
                    if let Some(principal) = pending.principal.take() {
                        driver.attach_auto_resume_principal(principal);
                    }
                    if let Some(seat) = pending.seat.take() {
                        seat.send_replace(driver.seat_wake());
                    }
                    Ok(driver.run_until_shutdown(stop).await?)
                },
            },
        }
    }
}
