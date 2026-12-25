//! Reads one provider call made only to keep a prompt cached. Its output is
//! dropped unread: the call belongs to no attempt, message or subscriber.

use crate::spend_budget::{CallBilling, CallRefusal};
use grapt_provider::{AttemptFragment, AttemptReader, StreamValidator, TokenUsage};

/// What a finished call billed.
#[derive(Debug)]
pub enum RefreshAnswer {
    /// The provider reported its final usage.
    Billed(Box<TokenUsage>),
    /// The provider refused it before its model ran.
    Refused(String),
    /// It ended without either, so its bill is unknown.
    Unknown(String),
}

/// Send the staged call and read it to its end. Dropping the future closes the
/// connection and frees the call's place on the transport.
pub async fn read_refresh(mut reader: AttemptReader) -> RefreshAnswer {
    let mut validator = StreamValidator::new();
    let mut billing = CallBilling::default();
    let mut refused = false;
    let mut problem = String::from("the provider's stream ended early");
    while let Some(fragment) = reader.next_fragment().await {
        let refusal = CallRefusal {
            unsent: reader.take_credential_refusal(),
            status: reader.take_http_refusal(),
        };
        refused |= billing.unbilled(Some(&fragment), refusal, reader.generation_started());
        if let Err(violation) = validator.accept(&fragment) {
            return RefreshAnswer::Unknown(violation.to_string());
        }
        if let AttemptFragment::ProviderTerminal { usage, .. } = fragment {
            return usage.map_or_else(
                || RefreshAnswer::Unknown("the provider reported no usage".into()),
                |usage| RefreshAnswer::Billed(Box::new(usage)),
            );
        }
        if let AttemptFragment::ProviderFailure { message, .. } = fragment {
            problem = message;
        }
    }
    if refused {
        RefreshAnswer::Refused(problem)
    } else {
        RefreshAnswer::Unknown(problem)
    }
}
