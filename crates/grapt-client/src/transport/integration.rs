//! Integration addresses use the engine's parsed DTO identities.
use super::*;
use crate::contract::IntegrationOperation;
use crate::identity::Spelled;
use grapt_api::wire::{CredentialIdDto, IntegrationAttemptIdDto, IntegrationIdDto};

impl WireRequest {
    pub fn integration(
        operation: Operation,
        integration: &IntegrationIdDto,
        attempt: Option<&IntegrationAttemptIdDto>,
    ) -> Result<Self, TransportError> {
        if !matches!(
            operation,
            Operation::Integration(IntegrationOperation::KeyConnect)
                | Operation::Integration(IntegrationOperation::OAuthConnect)
                | Operation::Integration(IntegrationOperation::OAuthStatus)
                | Operation::Integration(IntegrationOperation::OAuthCancel)
                | Operation::Integration(IntegrationOperation::OAuthComplete)
                | Operation::Integration(IntegrationOperation::EnvConnect)
                | Operation::Integration(IntegrationOperation::OAuthChallenge)
        ) {
            return Err(TransportError::Contract(
                crate::contract::ContractError::RequestRequired {
                    operation: operation.operation_id(),
                },
            ));
        }
        let mut path = operation.template().replace(
            "{integrationID}",
            &crate::percent::segment(integration.spelled()),
        );
        if path.contains("{attemptID}") {
            let attempt = attempt.ok_or(TransportError::Contract(
                crate::contract::ContractError::RequestRequired {
                    operation: operation.operation_id(),
                },
            ))?;
            path = path.replace("{attemptID}", &crate::percent::segment(attempt.spelled()));
        }
        Ok(Self {
            operation,
            path,
            query: Vec::new(),
            body: None,
        })
    }

    pub fn credential(
        operation: Operation,
        credential: &CredentialIdDto,
    ) -> Result<Self, TransportError> {
        if !matches!(
            operation,
            Operation::Integration(IntegrationOperation::CredentialRename)
                | Operation::Integration(IntegrationOperation::CredentialRemove)
        ) {
            return Err(TransportError::Contract(
                crate::contract::ContractError::RequestRequired {
                    operation: operation.operation_id(),
                },
            ));
        }
        Ok(Self {
            operation,
            path: operation.template().replace(
                "{credentialID}",
                &crate::percent::segment(credential.spelled()),
            ),
            query: Vec::new(),
            body: None,
        })
    }
}
